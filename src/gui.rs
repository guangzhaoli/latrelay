//! 图形界面（egui）。
//!
//! 布局：左侧导航（发送 / 接收 / 设置），右侧每页自上而下是
//! ① 状态卡：当前状态、最关键的一个数字、主按钮、告警；
//! ② 常用设置卡：只放必须选的东西；
//! ③ 音量/音效卡：可实时调节；
//! ④ 「高级」「详细统计」默认折叠。
//!
//! 开销原则：GUI 只读原子统计量，不碰音频路径；没在传输时几乎不重绘，
//! 传输中每 250ms 刷新一次。窗口被遮挡/最小化时 eframe 不渲染，音频线程不受影响。

use crate::audio::{self, SourceEntry};
use crate::config::{self, AppConfig, LatencyPreset};
use crate::i18n::tr;
use crate::net::{self, Found};
use crate::protocol;
use crate::receiver::{self, Receiver, State};
use crate::sender::{ChannelMode, Sender};
use crate::tray::{Cmd as TrayCmd, Labels as TrayLabels, Tray, View as TrayView};
use crate::ui_kit as k;
use eframe::egui::{self, Color32, RichText};
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// Apple 系统色（深浅色模式下都清楚）
const GREEN: Color32 = Color32::from_rgb(52, 199, 89);
const AMBER: Color32 = Color32::from_rgb(255, 159, 10);
const RED: Color32 = Color32::from_rgb(255, 69, 58);
const TRAY_SUPPORTED: bool = cfg!(any(target_os = "macos", windows));
const BLUE: Color32 = Color32::from_rgb(10, 132, 255);
const PURPLE: Color32 = Color32::from_rgb(175, 82, 222);
/// macOS 标题栏透明、内容铺到顶上：左上角红绿灯按钮占的高度。
const TITLEBAR_H: f32 = if cfg!(target_os = "macos") { 34.0 } else { 0.0 };

/// 预览参数（环境变量 `LATRELAY_PREVIEW`，例如 `tab=0,dark=1,lang=zh,open=1,h=900,send=1`）：
/// 用来不点鼠标就把界面摆成指定状态截图。预览模式不写配置、不建托盘、不自动检查更新。
#[derive(Default, Clone)]
struct Preview {
    tab: Option<u8>,
    dark: Option<bool>,
    lang: Option<crate::i18n::Language>,
    open: bool,
    size: Option<(f32, f32)>,
    scroll: f32,
    send: bool,
    recv: bool,
    /// 顶部显示一条示例错误。
    err: bool,
    /// 接收页切到「当作麦克风」（显示提示条）。
    mic: bool,
    /// 保留托盘图标（默认预览不建托盘）。
    tray: bool,
    /// 关闭窗口时隐藏到托盘。
    close: bool,
    /// 启动约 1.5 秒后把窗口内容截图写到这个文件（原始 RGBA，前面一行 `w h`），然后退出。
    shot: Option<String>,
    /// 覆盖本机显示名（截图时不暴露真实主机名）。
    name: Option<String>,
}

impl Preview {
    fn from_env() -> Option<Self> {
        let v = std::env::var("LATRELAY_PREVIEW").ok()?;
        let mut p = Preview::default();
        let (mut w, mut h) = (780.0, 720.0);
        let mut sized = false;
        for kv in v.split(',') {
            let (k, val) = kv.split_once('=').unwrap_or((kv, "1"));
            let num = val.parse::<f32>().ok();
            match k.trim() {
                "tab" => p.tab = val.parse().ok(),
                "dark" => p.dark = Some(val == "1"),
                "lang" => {
                    p.lang = Some(if val == "en" { crate::i18n::Language::En } else { crate::i18n::Language::Zh })
                }
                "open" => p.open = val == "1",
                "w" => {
                    w = num.unwrap_or(w);
                    sized = true
                }
                "h" => {
                    h = num.unwrap_or(h);
                    sized = true
                }
                "scroll" => p.scroll = num.unwrap_or(0.0),
                "send" => p.send = val == "1",
                "recv" => p.recv = val == "1",
                "err" => p.err = val == "1",
                "mic" => p.mic = val == "1",
                "tray" => p.tray = val == "1",
                "close" => p.close = val == "1",
                "shot" => p.shot = Some(val.to_string()),
                "name" => p.name = Some(val.to_string()),
                _ => {}
            }
        }
        if sized {
            p.size = Some((w, h));
        }
        Some(p)
    }
}

pub fn run(minimized: bool) -> anyhow::Result<()> {
    let mut cfg = config::load();
    let preview = Preview::from_env();
    if let Some(p) = &preview {
        cfg.tray = p.tray;
        cfg.start_minimized = false;
        if let Some(l) = p.lang {
            cfg.language = l;
        }
    }
    crate::i18n::set(cfg.language);
    // 有托盘时"启动时最小化"= 直接隐藏到托盘，不闪一下窗口
    let start_hidden = (minimized || cfg.start_minimized) && cfg.tray && TRAY_SUPPORTED;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(tr("LatRelay 低延迟音频中继", "LatRelay - Low-Latency Audio Relay"))
            .with_inner_size(preview.as_ref().and_then(|p| p.size).map(|(w, h)| [w, h]).unwrap_or([780.0, 720.0]))
            .with_min_inner_size([660.0, 520.0])
            .with_icon(crate::tray::window_icon())
            // macOS：标题栏透明、内容铺满窗口（和系统设置一样，侧边栏一直延伸到红绿灯下面）
            .with_fullsize_content_view(true)
            .with_titlebar_shown(false)
            .with_title_shown(false)
            .with_visible(!start_hidden),
        ..Default::default()
    };
    eframe::run_native(
        "LatRelay",
        options,
        Box::new(move |cc| {
            crate::ui_kit::install_fonts(&cc.egui_ctx);
            Ok(Box::new(App::new(&cc.egui_ctx, minimized, start_hidden, preview)))
        }),
    )
    .map_err(|e| anyhow::anyhow!(tf!("界面启动失败：{e}", "Failed to start UI: {e}")))
}

fn apply_theme(ctx: &egui::Context, dark: bool) {
    crate::ui_kit::apply_theme(ctx, dark);
}

#[derive(Clone, Copy, PartialEq)]
enum Level {
    Info,
    Warn,
    Error,
}

/// macOS「运行期间关闭 AWDL」开关的状态。
#[cfg(target_os = "macos")]
#[derive(Default)]
struct AwdlUi {
    guard: Option<crate::awdl::Guard>,
    started: Option<Instant>,
    /// 正在等用户输管理员密码。
    pending: Option<std::sync::mpsc::Receiver<Result<crate::awdl::Guard, crate::awdl::StartError>>>,
    /// awdl0 现在是否开着；None = 没有这个接口（不显示开关）。
    up: Option<bool>,
    polled: Option<Instant>,
    note: Option<(Level, String)>,
    /// 刚取消勾选：守护 1 秒内恢复 AWDL，这段时间显示"正在恢复"。
    restoring: Option<Instant>,
}

/// 接收端近 10 秒的健康状况（每秒采一个快照）。
#[derive(Default)]
struct Health {
    snaps: VecDeque<(Instant, u64, u64, u64)>,
}

impl Health {
    fn sample(&mut self, packets: u64, lost: u64, underruns: u64) {
        let now = Instant::now();
        if self.snaps.back().is_some_and(|s| now.duration_since(s.0) < Duration::from_secs(1)) {
            return;
        }
        self.snaps.push_back((now, packets, lost, underruns));
        while self.snaps.len() > 11 {
            self.snaps.pop_front();
        }
    }
    /// (丢包率%, 断音次数)
    fn last_10s(&self) -> (f64, u64) {
        match (self.snaps.front(), self.snaps.back()) {
            (Some(a), Some(b)) if b.0 > a.0 => {
                // 计数器在重建管线时可能归零，用饱和减法避免回绕出天文数字
                let pk = b.1.saturating_sub(a.1);
                let lost = b.2.saturating_sub(a.2);
                let pct = if pk + lost > 0 { lost as f64 * 100.0 / (pk + lost) as f64 } else { 0.0 };
                (pct, b.3.saturating_sub(a.3))
            }
            _ => (0.0, 0),
        }
    }
}

#[derive(Clone, PartialEq)]
enum UpdateState {
    Idle,
    Checking,
    Done(Result<crate::update::Outcome, String>),
}

struct App {
    cfg: AppConfig,
    sources: Vec<SourceEntry>,
    outputs: Vec<(String, bool)>,
    sender: Option<Sender>,
    receiver: Option<Receiver>,
    found: Arc<Mutex<Vec<Found>>>,
    scanning: Arc<Mutex<bool>>,
    last_scan: Instant,
    error: Option<String>,
    send_peak: f32,
    recv_peak: f32,
    last_bytes: (u64, Instant, f64),
    send_muted: bool,
    pin_text_s: String,
    pin_text_r: String,
    dirty: bool,
    /// 首帧时执行最小化（开机自启 / 设置了"启动时最小化"）。
    minimize_pending: bool,
    quitting: bool,
    login_item: bool,
    health: Health,
    recv_silent_since: Option<Instant>,
    send_silent_since: Option<Instant>,
    update: Arc<Mutex<UpdateState>>,
    tray: Option<Tray>,
    /// 窗口已隐藏到托盘。
    hidden: bool,
    last_tray_update: Instant,
    #[cfg(target_os = "macos")]
    awdl: AwdlUi,
    /// 预览模式（见 [`Preview`]）：不写配置。
    preview: Option<Preview>,
    /// 预览时的滚动位置只在前几帧设置一次。
    preview_frames: u32,
    shot_sent: bool,
}

impl App {
    fn new(ctx: &egui::Context, minimized: bool, start_hidden: bool, preview: Option<Preview>) -> Self {
        let mut cfg = config::load();
        cfg.apply_presets();
        if let Some(p) = &preview {
            cfg.tray = p.tray;
            cfg.close_to_minimize = p.close;
            cfg.start_minimized = false;
            cfg.update_auto = false;
            cfg.auto_send = p.send;
            cfg.auto_connect = false;
            if let Some(t) = p.tab {
                cfg.tab = t;
            }
            if let Some(d) = p.dark {
                cfg.dark = d;
            }
            if let Some(l) = p.lang {
                cfg.language = l;
            }
            if p.send {
                cfg.sender.tone = true;
            }
            if p.recv {
                cfg.receiver.server = "127.0.0.1".into();
                cfg.auto_connect = true;
            }
            if p.mic {
                cfg.mic_mode = true;
            }
            if let Some(n) = &p.name {
                cfg.device_name = n.clone();
            }
        }
        apply_theme(ctx, cfg.dark);
        let pin_s = pin_str(cfg.sender.pin);
        let pin_r = pin_str(cfg.receiver.pin);
        let minimize_pending = (minimized || cfg.start_minimized) && !start_hidden;
        let mut app = Self {
            cfg,
            sources: Vec::new(),
            outputs: Vec::new(),
            sender: None,
            receiver: None,
            found: Arc::new(Mutex::new(Vec::new())),
            scanning: Arc::new(Mutex::new(false)),
            last_scan: Instant::now() - Duration::from_secs(60),
            error: None,
            send_peak: 0.0,
            recv_peak: 0.0,
            last_bytes: (0, Instant::now(), 0.0),
            send_muted: false,
            pin_text_s: pin_s,
            pin_text_r: pin_r,
            dirty: false,
            minimize_pending,
            quitting: false,
            login_item: crate::autostart::is_enabled(),
            health: Health::default(),
            recv_silent_since: None,
            send_silent_since: None,
            update: Arc::new(Mutex::new(UpdateState::Idle)),
            tray: None,
            hidden: start_hidden,
            last_tray_update: Instant::now(),
            #[cfg(target_os = "macos")]
            awdl: AwdlUi::default(),
            preview,
            preview_frames: 0,
            shot_sent: false,
        };
        if app.preview.as_ref().is_some_and(|p| p.err) {
            app.error = Some(tr("（预览）连接失败：找不到发送端 192.168.1.20:47800，确认对方已开始发送", "(preview) Connection failed: no sender at 192.168.1.20:47800; make sure it has started").into());
        }
        app.refresh_devices();
        if app.cfg.update_auto && !app.update_source().is_empty() {
            app.check_update(ctx);
        }
        if app.cfg.tray {
            app.set_tray(ctx, true);
        }
        if start_hidden {
            if app.tray.is_some() {
                crate::tray::set_dock_visible(false);
            } else {
                // 托盘建不起来：退回到最小化，免得窗口找不回来
                app.hidden = false;
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            }
        }
        // 自动开始放在初始化里：窗口最小化/被遮挡时 ui() 不运行，不能依赖它
        if app.cfg.auto_send {
            app.start_sender();
        }
        if app.cfg.auto_connect && !app.cfg.receiver.server.trim().is_empty() {
            app.start_receiver();
        }
        // 默认启动就关闭 AWDL（AWDL 本来就关着时不弹密码框）
        #[cfg(target_os = "macos")]
        if app.cfg.awdl_off && app.preview.is_none() && crate::awdl::is_up() == Some(true) {
            app.awdl_start(ctx);
        }
        app
    }

    fn update_source(&self) -> String {
        let s = self.cfg.update_source.trim();
        if s.is_empty() { crate::update::default_source().to_string() } else { s.to_string() }
    }

    fn check_update(&mut self, ctx: &egui::Context) {
        let mut st = self.update.lock().unwrap();
        if *st == UpdateState::Checking {
            return;
        }
        *st = UpdateState::Checking;
        let (slot, src, ctx) = (self.update.clone(), self.update_source(), ctx.clone());
        std::thread::spawn(move || {
            let r = crate::update::check(&src).map_err(|e| format!("{e:#}"));
            *slot.lock().unwrap() = UpdateState::Done(r);
            ctx.request_repaint();
        });
    }

    /// 局域网里版本比本机新的发送端（名字, 版本）。
    fn newer_peer(&self) -> Option<(String, String)> {
        self.found
            .lock()
            .unwrap()
            .iter()
            .filter(|f| crate::update::is_newer(&f.info.app_version))
            .max_by_key(|f| crate::update::parse_version(&f.info.app_version))
            .map(|f| (f.info.name.clone(), f.info.app_version.clone()))
    }

    fn set_tray(&mut self, ctx: &egui::Context, on: bool) {
        if !on {
            self.tray = None;
            return;
        }
        if self.tray.is_none() {
            match Tray::new(ctx, &self.tray_view()) {
                Ok(t) => self.tray = Some(t),
                Err(e) => self.error = Some(tf!("托盘图标创建失败：{e:#}", "Failed to create tray icon: {e:#}")),
            }
        }
    }

    /// 托盘上显示的状态与菜单文字。
    fn tray_view(&self) -> TrayView {
        let mut parts = Vec::new();
        if let Some(s) = &self.sender {
            let n = s.stats.clients.lock().unwrap().len();
            parts.push(if n > 0 {
                tf!("发送中 · {n} 个设备在听", "Sending · {n} listening")
            } else {
                tr("发送中 · 等待连接", "Sending · waiting").to_string()
            });
        }
        if let Some(r) = &self.receiver {
            let st = &r.stats;
            parts.push(if st.state() == State::Streaming {
                tf!("接收中 · {:.1} ms", "Receiving · {:.1} ms", st.est_us.load(Ordering::Relaxed) as f64 / 1000.0)
            } else {
                tr("接收 · 正在连接", "Receiving · connecting").to_string()
            });
        }
        let status = if parts.is_empty() { tr("空闲", "Idle").to_string() } else { parts.join(tr("　", "  ")) };
        let server = self.cfg.receiver.server.trim();
        TrayView {
            tooltip: format!("LatRelay · {status}"),
            status,
            sending: self.sender.is_some(),
            receiving: self.receiver.is_some(),
            can_connect: !server.is_empty(),
            recv_muted: self.cfg.recv_muted,
            labels: TrayLabels {
                show: tr("显示主窗口", "Show window").into(),
                start_send: tr("开始发送", "Start sending").into(),
                stop_send: tr("停止发送", "Stop sending").into(),
                connect: if server.is_empty() {
                    tr("连接（先在窗口里选发送端）", "Connect (pick a sender in the window first)").into()
                } else {
                    tf!("连接 {server}", "Connect to {server}")
                },
                disconnect: tr("断开接收", "Disconnect").into(),
                mute: tr("接收静音", "Mute receiver").into(),
                quit: tr("退出 LatRelay", "Quit LatRelay").into(),
            },
        }
    }

    fn hide_to_tray(&mut self, ctx: &egui::Context) {
        self.hidden = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        crate::tray::set_dock_visible(false);
    }

    fn show_window(&mut self, ctx: &egui::Context) {
        self.hidden = false;
        crate::tray::set_dock_visible(true);
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    /// 后台化：有托盘就隐藏到托盘，否则最小化。
    fn to_background(&mut self, ctx: &egui::Context) {
        if self.tray.is_some() {
            self.hide_to_tray(ctx);
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        }
    }

    fn set_recv_muted(&mut self, m: bool) {
        self.cfg.recv_muted = m;
        if let Some(r) = &self.receiver {
            r.jitter.set_gain(self.recv_gain());
        }
        self.dirty = true;
    }

    fn handle_tray(&mut self, ctx: &egui::Context) {
        for cmd in crate::tray::drain() {
            eprintln!("[tray] handling {cmd:?} (window {})", if self.hidden { "hidden" } else { "shown" });
            match cmd {
                TrayCmd::Show => self.show_window(ctx),
                TrayCmd::ToggleSend => {
                    if self.sender.take().is_none() {
                        self.start_sender();
                    }
                }
                TrayCmd::ToggleRecv => {
                    if self.receiver.take().is_none() && !self.cfg.receiver.server.trim().is_empty() {
                        self.start_receiver();
                    }
                }
                TrayCmd::ToggleMute => self.set_recv_muted(!self.cfg.recv_muted),
                TrayCmd::Quit => {
                    self.quitting = true;
                    if self.hidden {
                        // 隐藏状态下也要能退出：先恢复 Dock，再关窗口
                        crate::tray::set_dock_visible(true);
                    }
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            // 后台操作出错时把窗口叫出来，让人看到错误
            if self.error.is_some() && self.hidden {
                self.show_window(ctx);
            }
        }
        if self.tray.is_some() && self.last_tray_update.elapsed() >= Duration::from_millis(500) {
            self.last_tray_update = Instant::now();
            let v = self.tray_view();
            if let Some(t) = &mut self.tray {
                t.update(&v);
            }
        }
        if self.dirty {
            self.save();
        }
    }

    fn refresh_devices(&mut self) {
        self.sources = audio::list_sources();
        self.outputs = audio::list_outputs();
    }

    fn scan(&mut self, ctx: &egui::Context) {
        let mut busy = self.scanning.lock().unwrap();
        if *busy {
            return;
        }
        *busy = true;
        self.last_scan = Instant::now();
        let found = self.found.clone();
        let scanning = self.scanning.clone();
        let port = protocol::DEFAULT_PORT;
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let r = net::discover(port, Duration::from_millis(700));
            *found.lock().unwrap() = r;
            *scanning.lock().unwrap() = false;
            ctx.request_repaint();
        });
    }

    fn save(&mut self) {
        if self.preview.is_none() {
            config::save(&self.cfg);
        }
        self.dirty = false;
    }

    fn start_sender(&mut self) {
        self.save();
        match Sender::start(self.cfg.sender.clone(), self.cfg.device_name.clone()) {
            Ok(s) => {
                s.dsp.muted.store(self.send_muted, Ordering::Relaxed);
                self.sender = Some(s);
                self.error = None;
                self.send_silent_since = None;
            }
            Err(e) => self.error = Some(tf!("发送端启动失败：{e:#}", "Failed to start sender: {e:#}")),
        }
    }

    fn start_receiver(&mut self) {
        self.save();
        match Receiver::start(self.cfg.receiver.clone(), self.cfg.device_name.clone()) {
            Ok(r) => {
                r.jitter.set_gain(self.recv_gain());
                self.receiver = Some(r);
                self.error = None;
                self.health = Health::default();
                self.recv_silent_since = None;
            }
            Err(e) => self.error = Some(tf!("连接失败：{e:#}", "Connection failed: {e:#}")),
        }
    }

    fn recv_gain(&self) -> f32 {
        if self.cfg.recv_muted {
            0.0
        } else {
            crate::dsp::db_to_lin(self.cfg.receiver.gain_db)
        }
    }

    // ———————————————————————— 发送端 ————————————————————————
    fn ui_sender(&mut self, ui: &mut egui::Ui) {
        let running = self.sender.is_some();
        let pal = k::pal(ui);
        page_title(
            ui,
            tr("发送", "Send"),
            tr("把本机的声音（游戏、系统声音）或麦克风发给局域网里的其他设备", "Send this device's audio (games, system sound) or mic to other devices on the LAN"),
        );

        // ① 状态
        let mut toggle = false;
        let mut alerts: Vec<(Level, String)> = Vec::new();
        ui.add_space(6.0);
        k::group(ui, |ui| {
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                k::icon_tile(ui, k::Icon::Send, if running { pal.green } else { pal.accent }, 40.0);
                ui.add_space(4.0);
                // 右边留出主按钮的位置，说明文字在这之内换行
                let text_w = (ui.available_width() - 130.0).max(160.0);
                ui.vertical(|ui| {
                    ui.set_max_width(text_w);
                    ui.spacing_mut().item_spacing.y = 2.0;
                    if let Some(s) = &self.sender {
                        let n = s.stats.clients.lock().unwrap().len();
                        let big = if n == 0 {
                            tr("正在发送 · 等待接收端连接", "Sending · waiting for receivers").to_string()
                        } else {
                            tf!("正在发送 · {n} 台设备在听", "Sending · {n} device(s) listening")
                        };
                        ui.label(k::semibold(big, 15.0).color(pal.label));
                        let ips = net::display_ipv4();
                        let main = ips.first().map(|i| i.to_string()).unwrap_or_else(|| tr("未联网", "Offline").into());
                        let r = ui.label(
                            RichText::new(if ips.len() > 1 {
                                tf!("本机地址 {main}:{}　（另有 {} 个地址）", "Address {main}:{}  (+{} more)", s.port, ips.len() - 1)
                            } else {
                                tf!("本机地址 {main}:{}", "Address {main}:{}", s.port)
                            })
                            .size(12.0)
                            .color(pal.secondary),
                        );
                        if ips.len() > 1 {
                            r.on_hover_text(tf!(
                                "所有地址（虚拟网卡 / VPN 排在后面）：\n{}",
                                "All addresses (virtual adapters / VPN last):\n{}",
                                ips.iter().map(|i| i.to_string()).collect::<Vec<_>>().join("\n")
                            ));
                        }
                    } else {
                        ui.label(k::semibold(tr("未开始发送", "Not sending"), 15.0).color(pal.label));
                        ui.label(
                            RichText::new(tr("选好音源后点「开始发送」；另一台设备打开 LatRelay → 接收就能找到本机", "Pick a source and press Start; other devices find this one under LatRelay → Receive"))
                                .size(12.0)
                                .color(pal.secondary),
                        );
                    }
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (t, c) = if running { (tr("停止发送", "Stop"), RED) } else { (tr("开始发送", "Start sending"), GREEN) };
                    if primary_button(ui, t, c).clicked() {
                        toggle = true;
                    }
                });
            });
            ui.add_space(10.0);
            if let Some(s) = &self.sender {
                let st = &s.stats;
                let raw = st.take_peak();
                self.send_peak = (self.send_peak * 0.7).max(raw);
                let r = ui.available_rect_before_wrap();
                ui.painter().hline(r.left()..=r.right(), r.top(), egui::Stroke::new(0.5, pal.separator));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(tr("电平", "Level")).size(12.0).color(pal.secondary));
                    level_meter(ui, self.send_peak);
                });
                ui.add_space(8.0);
                // 告警
                if let Some(e) = st.last_error.lock().unwrap().as_ref() {
                    alerts.push((Level::Error, e.clone()));
                }
                let n = st.clients.lock().unwrap().len();
                if raw < 3e-4 && n > 0 {
                    let t = *self.send_silent_since.get_or_insert_with(Instant::now);
                    if t.elapsed() > Duration::from_secs(5) && !self.send_muted {
                        alerts.push((
                            Level::Info,
                            tr(
                                "音源一直没有声音：确认游戏的声音是从所选设备播放的，或换一个音源",
                                "Source is silent: make sure the game plays through the selected device, or pick another source",
                            )
                            .into(),
                        ));
                    }
                } else {
                    self.send_silent_since = None;
                }
                let ab = st.auto_buffer.load(Ordering::Relaxed);
                if ab > 0 {
                    alerts.push((Level::Info, tf!(
                        "采集设备多次超时（xrun），缓冲已自动加大到 {ab} 帧",
                        "Capture device had repeated xruns; buffer auto-increased to {ab} frames"
                    )));
                }
                for (lv, t) in &alerts {
                    banner(ui, *lv, t);
                    ui.add_space(8.0);
                }
            }
        });
        if toggle {
            if running {
                self.sender = None;
            } else {
                self.start_sender();
            }
        }
        let running = self.sender.is_some();

        // ② 音源与延迟
        k::section(
            ui,
            tr("音源与延迟", "Source & latency"),
            if running { tr("发送中不能修改，先停止发送", "Locked while sending; stop first") } else { "" },
        );
        k::group(ui, |ui| {
            ui.add_enabled_ui(!running, |ui| {
                let mut f = k::Form::new();
                f.row(ui, tr("音源", "Source"), |ui| {
                    if k::push_small(ui, tr("刷新", "Refresh")).on_hover_text(tr("重新扫描音频设备", "Rescan audio devices")).clicked() {
                        self.refresh_devices();
                    }
                    let cur = self
                        .sources
                        .iter()
                        .find(|s| s.loopback == self.cfg.sender.loopback && Some(&s.name) == self.cfg.sender.source.as_ref())
                        .map(|s| s.label())
                        .unwrap_or_else(|| {
                            if self.cfg.sender.loopback { tr("[系统声音] 默认播放设备", "[System audio] Default output").into() } else { tr("[麦克风] 默认输入设备", "[Mic] Default input").into() }
                        });
                    let w = (ui.available_width() - 40.0).clamp(160.0, 320.0);
                    k::popup("src", w, cur).show_ui(ui, |ui| {
                        ui.label(RichText::new(tr("系统声音（本机正在播放的）", "System audio (what's playing here)")).weak().small());
                        if ui.selectable_label(self.cfg.sender.loopback && self.cfg.sender.source.is_none(), tr("[系统声音] 默认播放设备", "[System audio] Default output")).clicked() {
                            self.cfg.sender.loopback = true;
                            self.cfg.sender.source = None;
                            self.dirty = true;
                        }
                        for s in self.sources.iter().filter(|s| s.loopback) {
                            let sel = self.cfg.sender.loopback && Some(&s.name) == self.cfg.sender.source.as_ref();
                            if ui.selectable_label(sel, s.label()).clicked() {
                                self.cfg.sender.loopback = true;
                                self.cfg.sender.source = Some(s.name.clone());
                                self.dirty = true;
                            }
                        }
                        ui.separator();
                        ui.label(RichText::new(tr("麦克风 / 输入设备", "Mic / input devices")).weak().small());
                        if ui.selectable_label(!self.cfg.sender.loopback && self.cfg.sender.source.is_none(), tr("[麦克风] 默认输入设备", "[Mic] Default input")).clicked() {
                            self.cfg.sender.loopback = false;
                            self.cfg.sender.source = None;
                            self.dirty = true;
                        }
                        for s in self.sources.iter().filter(|s| !s.loopback) {
                            let sel = !self.cfg.sender.loopback && Some(&s.name) == self.cfg.sender.source.as_ref();
                            if ui.selectable_label(sel, s.label()).clicked() {
                                self.cfg.sender.loopback = false;
                                self.cfg.sender.source = Some(s.name.clone());
                                self.dirty = true;
                            }
                        }
                    });
                });
                let p = self.cfg.sender_preset;
                let h = match (p.buffer_frames(), p.max_packet_ms()) {
                    (Some(b), Some(m)) => tf!(
                        "采集缓冲 {b} 帧，每包最长 {m} ms；采到多少发多少，不攒包",
                        "Capture buffer {b} frames, packets up to {m} ms; sent as captured, no batching"
                    ),
                    _ => tr("在「高级设置」里手动设置采集缓冲和每包上限", "Set capture buffer and packet limit under Advanced").into(),
                };
                f.row_note(ui, tr("延迟档位", "Preset"), &h, |ui| {
                    if preset_combo(ui, "spreset", &mut self.cfg.sender_preset) {
                        self.cfg.apply_presets();
                        self.dirty = true;
                    }
                });
            });
        });

        // ③ 音量与音效（实时）
        let dsp = self.sender.as_ref().map(|s| s.dsp.clone());
        // 正在发送时的实际采样率（降噪只支持 48kHz）
        let src_rate = self.sender.as_ref().map(|s| s.stats.sample_rate.load(Ordering::Relaxed)).filter(|r| *r != 0);
        k::section(ui, tr("音量与音效", "Volume & effects"), tr("可随时调节", "Adjustable anytime"));
        k::group(ui, |ui| {
            ui.spacing_mut().slider_width = (ui.available_width() - 330.0).clamp(100.0, 200.0);
            let mut f = k::Form::new();
            f.row(ui, tr("音量增益", "Gain"), |ui| {
                if k::toggle_button(ui, &mut self.send_muted, tr("静音", "Mute")).changed()
                    && let Some(d) = &dsp
                {
                    d.muted.store(self.send_muted, Ordering::Relaxed);
                }
                k::value_label(ui, format!("{:+.1} dB", self.cfg.sender.gain_db));
                if ui.add(egui::Slider::new(&mut self.cfg.sender.gain_db, -20.0..=20.0).show_value(false)).changed() {
                    if let Some(d) = &dsp {
                        d.set_gain_db(self.cfg.sender.gain_db);
                    }
                    self.dirty = true;
                }
            });
            f.row(ui, tr("噪声门", "Noise gate"), |ui| {
                if k::switch(ui, &mut self.cfg.sender.gate)
                    .on_hover_text(tr("低于阈值的声音（底噪、呼吸声）直接静音，零延迟", "Mutes sound below the threshold (hiss, breathing); zero latency"))
                    .changed()
                {
                    if let Some(d) = &dsp {
                        d.gate_enabled.store(self.cfg.sender.gate, Ordering::Relaxed);
                    }
                    self.dirty = true;
                }
                ui.add_space(6.0);
                ui.add_enabled_ui(self.cfg.sender.gate, |ui| {
                    k::value_label(ui, format!("{:.0} dB", self.cfg.sender.gate_db));
                    if ui.add(egui::Slider::new(&mut self.cfg.sender.gate_db, -80.0..=-20.0).show_value(false)).changed() {
                        if let Some(d) = &dsp {
                            d.set_gate_db(self.cfg.sender.gate_db);
                        }
                        self.dirty = true;
                    }
                });
            });
            let denoise_warn = self.cfg.sender.denoise && src_rate.is_some_and(|r| r != 48000);
            let denoise_note = match src_rate.filter(|r| *r != 48000) {
                Some(r) if self.cfg.sender.denoise => tf!(
                    "当前音源是 {r} Hz，降噪没有生效（可在系统声音设置里把该设备改成 48000 Hz）",
                    "Source is {r} Hz, so denoise is inactive (set the device to 48000 Hz in system sound settings)"
                ),
                _ => tr("RNNoise：去键盘声、风扇声；会增加 10ms 延迟，仅 48kHz", "RNNoise: removes keyboard and fan noise; adds 10 ms latency, 48 kHz only").into(),
            };
            f.row_note_warn(ui, tr("AI 降噪", "AI denoise"), &denoise_note, denoise_warn, |ui| {
                if k::switch(ui, &mut self.cfg.sender.denoise).changed() {
                    if let Some(d) = &dsp {
                        d.denoise_enabled.store(self.cfg.sender.denoise, Ordering::Relaxed);
                    }
                    self.dirty = true;
                }
            });
            // 回声消除 / 自动增益只对麦克风有意义
            if !self.cfg.sender.loopback {
                let aec_warn = self.cfg.sender.aec && self.receiver.is_none();
                let aec_note = if aec_warn {
                    tr("本机没在接收，暂时没有要消除的声音", "Not receiving here, nothing to cancel yet")
                } else {
                    tr("用扬声器收听时，消掉漏进麦克风的对方声音", "Removes remote audio leaking from speakers into the mic")
                };
                f.row_note_warn(ui, tr("回声消除", "Echo cancellation"), aec_note, aec_warn, |ui| {
                    if k::switch(ui, &mut self.cfg.sender.aec)
                        .on_hover_text(tr(
                            "只能消除本机 LatRelay 接收端正在播放的声音（例如用这台电脑既听游戏声又当麦克风）。\n其他软件播放的声音不在参考信号里，消不掉。戴耳机时不需要开。",
                            "Only cancels audio played by this device's LatRelay receiver (e.g. this PC plays game audio and is also the mic).\nSound from other apps is not in the reference signal and cannot be removed. Not needed with headphones.",
                        ))
                        .changed()
                    {
                        if let Some(d) = &dsp {
                            d.aec_enabled.store(self.cfg.sender.aec, Ordering::Relaxed);
                        }
                        self.dirty = true;
                    }
                });
                f.row_note(ui, tr("自动增益", "Auto gain"), tr("把忽大忽小的人声拉到稳定音量", "Evens out voice volume"), |ui| {
                    if k::switch(ui, &mut self.cfg.sender.agc).changed() {
                        if let Some(d) = &dsp {
                            d.agc_enabled.store(self.cfg.sender.agc, Ordering::Relaxed);
                        }
                        self.dirty = true;
                    }
                });
            }
        });
        if self.cfg.sender.denoise || (!self.cfg.sender.loopback && (self.cfg.sender.aec || self.cfg.sender.agc)) {
            ui.add_space(4.0);
            k::footnote(
                ui,
                tr(
                    "降噪 / 回声消除 / 自动增益共用同一个 10ms 处理块：开几个都只多 10ms 延迟。",
                    "Noise suppression, echo cancellation and auto gain share one 10 ms block: any combination adds only 10 ms.",
                ),
            );
        }

        // 已连接的设备
        if let Some(s) = &self.sender {
            let clients = s.stats.clients.lock().unwrap().clone();
            if !clients.is_empty() {
                k::section(ui, tr("正在收听的设备", "Listening devices"), "");
                k::group(ui, |ui| {
                    let mut f = k::Form::new();
                    for c in clients {
                        f.row(ui, &c.name, |ui| {
                            ui.label(
                                RichText::new(tf!("{}　已连接 {}", "{}  connected {}", c.addr.ip(), fmt_secs(c.since.elapsed().as_secs())))
                                    .size(12.0)
                                    .color(pal.secondary),
                            );
                            let (r, _) = ui.allocate_exact_size(egui::vec2(8.0, 14.0), egui::Sense::hover());
                            ui.painter().circle_filled(r.center(), 3.5, pal.green);
                        });
                    }
                });
            }
        }

        // ④ 高级
        ui.add_space(10.0);
        let open = self.preview.as_ref().is_some_and(|p| p.open);
        k::disclosure(tr("高级设置", "Advanced")).id_salt("send_adv").default_open(open).show_unindented(ui, |ui| {
            if running {
                k::footnote(ui, tr("发送中不能修改，先停止发送", "Locked while sending; stop first"));
            }
            k::group(ui, |ui| {
                ui.add_enabled_ui(!running, |ui| {
                    let mut f = k::Form::new();
                    let custom = self.cfg.sender_preset == LatencyPreset::Custom;
                    let fixed = tr("由延迟档位决定；选「自定义」后可修改", "Set by the latency preset; choose Custom to edit");
                    f.row_note(ui, tr("设备缓冲", "Device buffer"), if custom { "" } else { fixed }, |ui| {
                        ui.add_enabled_ui(custom, |ui| buffer_combo(ui, "sbuf", &mut self.cfg.sender.buffer_frames, &mut self.dirty));
                    });
                    f.row_note(ui, tr("每包上限", "Packet limit"), if custom { "" } else { fixed }, |ui| {
                        ui.add_enabled_ui(custom, |ui| {
                            k::popup("pkt", 120.0, format!("{} ms", self.cfg.sender.packet_ms)).show_ui(ui, |ui| {
                                for v in [1.0f32, 2.0, 5.0, 10.0] {
                                    if ui.selectable_value(&mut self.cfg.sender.packet_ms, v, format!("{v} ms")).changed() {
                                        self.dirty = true;
                                    }
                                }
                            });
                        });
                    });
                    f.row(ui, tr("声道", "Channels"), |ui| {
                        if k::segmented(
                            ui,
                            &mut self.cfg.sender.channels,
                            &[(ChannelMode::Auto, tr("自动", "Auto")), (ChannelMode::Mono, tr("单声道", "Mono")), (ChannelMode::Stereo, tr("立体声", "Stereo"))],
                        ) {
                            self.dirty = true;
                        }
                    });
                    f.row_note(ui, tr("配对码", "Pairing code"), tr("防止局域网里其他人误连（不是加密）", "Prevents accidental connections on the LAN (not encryption)"), |ui| {
                        if ui.add(egui::TextEdit::singleline(&mut self.pin_text_s).desired_width(90.0).hint_text(tr("不设置", "None"))).changed() {
                            self.cfg.sender.pin = self.pin_text_s.trim().parse().unwrap_or(0);
                            self.dirty = true;
                        }
                    });
                    f.row(ui, tr("端口", "Port"), |ui| {
                        if ui.add(egui::DragValue::new(&mut self.cfg.sender.port).range(1024..=65535)).changed() {
                            self.dirty = true;
                        }
                    });
                    f.row_note(ui, tr("测试音", "Test tone"), tr("发送 440Hz 测试音代替真实声音", "Send a 440 Hz test tone instead of real audio"), |ui| {
                        if k::switch(ui, &mut self.cfg.sender.tone).changed() {
                            self.dirty = true;
                        }
                    });
                    if cfg!(windows) {
                        f.row_note(ui, tr("最小音频引擎周期", "Minimum engine period"), tr("约降低 7ms（Windows）", "About 7 ms lower (Windows)"), |ui| {
                            if k::switch(ui, &mut self.cfg.sender.win_lowlat)
                                .on_hover_text(tr("用 IAudioClient3 把系统音频引擎周期从 10ms 降到驱动支持的最小值（通常 2.67ms）", "Uses IAudioClient3 to lower the system audio engine period from 10 ms to the driver's minimum (usually 2.67 ms)"))
                                .changed()
                            {
                                self.dirty = true;
                            }
                        });
                    }
                });
            });
        });

        if let Some(s) = &self.sender {
            let st = &s.stats;
            ui.add_space(4.0);
            k::disclosure(tr("详细信息", "Details")).id_salt("send_detail").default_open(open).show_unindented(ui, |ui| {
                k::group(ui, |ui| {
                    ui.add_space(8.0);
                    egui::Grid::new("send_det_g").num_columns(4).spacing([18.0, 6.0]).show(ui, |ui| {
                        kv(ui, tr("音源", "Source"), st.source.lock().unwrap().clone());
                        kv(ui, tr("格式", "Format"), tf!("{} Hz / {} 声道", "{} Hz / {} ch", st.sample_rate.load(Ordering::Relaxed), st.channels.load(Ordering::Relaxed)));
                        ui.end_row();
                        kv(ui, tr("采集延迟", "Capture latency"), format!("{:.2} ms", st.capture_latency_us.load(Ordering::Relaxed) as f64 / 1000.0));
                        kv(ui, tr("采集→发出", "Capture → send"), format!("{:.2} ms", st.send_delay_us.load(Ordering::Relaxed) as f64 / 1000.0));
                        ui.end_row();
                        kv(ui, tr("设备回调", "Device callback"), tf!("{} 帧", "{} frames", st.callback_frames.load(Ordering::Relaxed)));
                        kv(ui, tr("最近一包", "Last packet"), tf!("{} 帧", "{} frames", st.packet_frames.load(Ordering::Relaxed)));
                        ui.end_row();
                        kv(ui, tr("设备 xrun", "Device xruns"), st.device_xruns.load(Ordering::Relaxed).to_string());
                        kv(ui, tr("单次发送最长", "Max send time"), format!("{} µs", st.send_max_us.load(Ordering::Relaxed)));
                        ui.end_row();
                    });
                    if let Some(e) = st.engine.lock().unwrap().as_ref() {
                        ui.label(RichText::new(tf!("Windows 音频引擎：{e}", "Windows audio engine: {e}")).size(12.0).color(pal.secondary));
                    }
                    ui.add_space(8.0);
                });
            });
        }
    }

    // ———————————————————————— 接收端 ————————————————————————
    fn ui_receiver(&mut self, ui: &mut egui::Ui) {
        let running = self.receiver.is_some();
        let pal = k::pal(ui);
        page_title(
            ui,
            tr("接收", "Receive"),
            tr("播放另一台设备的声音，或把它当作本机的麦克风", "Play another device's audio, or use it as this device's microphone"),
        );

        // ① 状态
        let mut toggle = false;
        ui.add_space(6.0);
        k::group(ui, |ui| {
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                let state = self.receiver.as_ref().map(|r| r.stats.state());
                let tile = match state {
                    Some(State::Streaming) => pal.green,
                    Some(State::Rejected | State::Error) => pal.red,
                    Some(_) => pal.orange,
                    None => pal.orange,
                };
                k::icon_tile(ui, k::Icon::Receive, tile, 40.0);
                ui.add_space(4.0);
                let text_w = (ui.available_width() - 130.0).max(160.0);
                ui.vertical(|ui| {
                    ui.set_max_width(text_w);
                    ui.spacing_mut().item_spacing.y = 2.0;
                    if let Some(r) = &self.receiver {
                        let st = &r.stats;
                        let state = st.state();
                        let c = match state {
                            State::Streaming => pal.green,
                            State::Rejected | State::Error => pal.red,
                            _ => pal.orange,
                        };
                        let who = st.sender_name.lock().unwrap().clone();
                        let src = st.sender_source.lock().unwrap().clone();
                        let chip = if who.is_empty() { state.label().to_string() } else { format!("{} · {} · {}", state.label(), who, src) };
                        status_chip(ui, c, &chip);
                        if state == State::Streaming {
                            let est = st.est_us.load(Ordering::Relaxed) as f64 / 1000.0;
                            let avg = st.est_avg_us.load(Ordering::Relaxed) as f64 / 1000.0;
                            let max = st.est_max_us.load(Ordering::Relaxed) as f64 / 1000.0;
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                ui.label(k::semibold(format!("{est:.1}"), 30.0).color(pal.label));
                                ui.label(RichText::new(tr("ms 端到端延迟", "ms end-to-end")).size(13.0).color(pal.secondary));
                            });
                            ui.label(
                                RichText::new(tf!("近 10 秒：平均 {avg:.1} ms，最大 {max:.1} ms", "Last 10 s: avg {avg:.1} ms, max {max:.1} ms"))
                                    .size(12.0)
                                    .color(pal.secondary),
                            );
                        } else {
                            ui.label(k::semibold(tf!("正在连接 {}", "Connecting to {}", r.server), 15.0).color(pal.label));
                        }
                    } else {
                        ui.label(k::semibold(tr("未连接", "Not connected"), 15.0).color(pal.label));
                        ui.label(
                            RichText::new(tr("在下方选一个发送端，然后点「连接」；断线后会自动重连", "Choose a sender below and press Connect; reconnects automatically if dropped"))
                                .size(12.0)
                                .color(pal.secondary),
                        );
                    }
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let can = running || !self.cfg.receiver.server.trim().is_empty();
                    let (t, c) = if running { (tr("断开", "Disconnect"), RED) } else { (tr("连接", "Connect"), GREEN) };
                    if ui.add_enabled_ui(can, |ui| primary_button(ui, t, c)).inner.clicked() {
                        toggle = true;
                    }
                });
            });
            ui.add_space(10.0);
            if let Some(r) = &self.receiver {
                let raw = r.jitter.take_peak();
                self.recv_peak = (self.recv_peak * 0.7).max(raw);
                let rr = ui.available_rect_before_wrap();
                ui.painter().hline(rr.left()..=rr.right(), rr.top(), egui::Stroke::new(0.5, pal.separator));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(tr("电平", "Level")).size(12.0).color(pal.secondary));
                    level_meter(ui, self.recv_peak);
                });
                ui.add_space(8.0);
                let alerts = self.receiver_alerts(raw);
                for (lv, t) in &alerts {
                    banner(ui, *lv, t);
                    ui.add_space(8.0);
                }
            }
        });
        if toggle {
            if running {
                eprintln!("[ui] disconnect");
                self.receiver = None;
            } else {
                eprintln!("[ui] connect {}", self.cfg.receiver.server);
                self.start_receiver();
            }
        }
        let running = self.receiver.is_some();

        // ② 连接
        k::section(
            ui,
            tr("连接", "Connection"),
            if running { tr("已连接时不能修改，先断开", "Locked while connected; disconnect first") } else { "" },
        );
        k::group(ui, |ui| {
            ui.add_enabled_ui(!running, |ui| {
                let mut f = k::Form::new();
                f.row(ui, tr("用途", "Mode"), |ui| {
                    if k::segmented(
                        ui,
                        &mut self.cfg.mic_mode,
                        &[(false, tr("播放到耳机 / 音箱", "Play on speakers")), (true, tr("当作本机麦克风", "Use as microphone"))],
                    ) {
                        self.dirty = true;
                    }
                });
                if self.cfg.mic_mode {
                    f.full(ui, |ui| self.mic_mode_hint(ui));
                }
                f.row(ui, tr("地址", "Address"), |ui| {
                    if ui
                        .add(egui::TextEdit::singleline(&mut self.cfg.receiver.server).hint_text(tr("IP、IP:端口 或主机名", "IP, IP:port or hostname")).desired_width(220.0))
                        .changed()
                    {
                        self.dirty = true;
                    }
                });
                f.row(ui, tr("输出到", "Output"), |ui| {
                    if k::push_small(ui, tr("刷新", "Refresh")).on_hover_text(tr("重新扫描音频设备", "Rescan audio devices")).clicked() {
                        self.refresh_devices();
                    }
                    let cur = self.cfg.receiver.output.clone().unwrap_or_else(|| tr("系统默认（跟随切换）", "System default (follows changes)").into());
                    let w = (ui.available_width() - 40.0).clamp(160.0, 300.0);
                    k::popup("out", w, cur).show_ui(ui, |ui| {
                        if ui.selectable_label(self.cfg.receiver.output.is_none(), tr("系统默认（跟随切换）", "System default (follows changes)")).clicked() {
                            self.cfg.receiver.output = None;
                            self.dirty = true;
                        }
                        for (n, d) in &self.outputs {
                            let mut t = n.clone();
                            if *d {
                                t += tr("（默认）", " (default)");
                            }
                            if audio::is_virtual_cable(n) {
                                t += tr("　[虚拟声卡]", "  [virtual cable]");
                            }
                            if ui.selectable_label(self.cfg.receiver.output.as_ref() == Some(n), t).clicked() {
                                self.cfg.receiver.output = Some(n.clone());
                                self.dirty = true;
                            }
                        }
                    });
                });
            });
        });

        // 局域网里的发送端（连接后隐藏）
        if !running {
            let busy = *self.scanning.lock().unwrap();
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.add_space(2.0);
                ui.label(k::semibold(tr("局域网里的发送端", "Senders on LAN"), 13.0).color(pal.label));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if busy {
                        ui.spinner();
                    } else if k::push_small(ui, tr("重新搜索", "Rescan")).clicked() {
                        self.scan(ui.ctx());
                    }
                });
            });
            ui.add_space(2.0);
            let found = self.found.lock().unwrap().clone();
            k::group(ui, |ui| {
                if found.is_empty() {
                    ui.add_space(10.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(tr(
                                "还没找到。确认对方已点「开始发送」且在同一个局域网，或在上面手动输入地址。",
                                "None found yet. Make sure the other device clicked Start sending and is on the same LAN, or enter an address above.",
                            ))
                            .size(12.0)
                            .color(pal.secondary),
                        )
                        .wrap(),
                    );
                    ui.add_space(10.0);
                }
                let mut f = k::Form::new();
                for fd in &found {
                    let sel = self.cfg.receiver.server == fd.addr.to_string();
                    let mut sub = format!("{} · {} · {}", fd.addr.ip(), fd.info.source, fd.info.os);
                    if fd.info.needs_pin {
                        sub += tr(" · 需要配对码", " · pairing code required");
                    }
                    if f.choice(ui, sel, &fd.info.name, &sub) {
                        self.cfg.receiver.server = fd.addr.to_string();
                        self.dirty = true;
                    }
                }
            });
        }

        // ③ 延迟与音量（实时）
        k::section(ui, tr("延迟与音量", "Latency & volume"), tr("可随时调节", "Adjustable anytime"));
        k::group(ui, |ui| {
            ui.spacing_mut().slider_width = (ui.available_width() - 330.0).clamp(100.0, 200.0);
            let mut f = k::Form::new();
            let mut hint = self.cfg.preset.hint().to_string();
            if running {
                hint += tr("（设备缓冲在重新连接后生效）", " (device buffer applies after reconnecting)");
            }
            f.row_note(ui, tr("延迟档位", "Preset"), &hint, |ui| {
                if preset_combo(ui, "rpreset", &mut self.cfg.preset) {
                    self.cfg.apply_presets();
                    self.dirty = true;
                    if let Some(rx) = &self.receiver {
                        rx.set_target(self.cfg.receiver.target_ms, self.cfg.receiver.adaptive);
                    }
                }
            });
            f.row(ui, tr("音量", "Volume"), |ui| {
                let m = k::toggle_button(ui, &mut self.cfg.recv_muted, tr("静音", "Mute"));
                k::value_label(ui, format!("{:+.1} dB", self.cfg.receiver.gain_db));
                let g = ui.add(egui::Slider::new(&mut self.cfg.receiver.gain_db, -30.0..=12.0).show_value(false));
                if g.changed() || m.changed() {
                    self.dirty = true;
                    if let Some(rx) = &self.receiver {
                        rx.jitter.set_gain(self.recv_gain());
                    }
                }
            });
        });

        // ④ 高级
        ui.add_space(10.0);
        let open = self.preview.as_ref().is_some_and(|p| p.open);
        k::disclosure(tr("高级设置", "Advanced")).id_salt("recv_adv").default_open(open).show_unindented(ui, |ui| {
            let custom = self.cfg.preset == LatencyPreset::Custom;
            let fixed = tr("由延迟档位决定；选「自定义」后可修改", "Set by the latency preset; choose Custom to edit");
            k::group(ui, |ui| {
                ui.spacing_mut().slider_width = (ui.available_width() - 300.0).clamp(100.0, 220.0);
                let mut f = k::Form::new();
                f.row_note(ui, tr("抖动缓冲", "Jitter buffer"), if custom { "" } else { fixed }, |ui| {
                    ui.add_enabled_ui(custom, |ui| {
                        k::value_label(ui, format!("{:.1} ms", self.cfg.receiver.target_ms));
                        let r = ui.add(egui::Slider::new(&mut self.cfg.receiver.target_ms, 0.5..=50.0).logarithmic(true).show_value(false));
                        if r.changed() {
                            self.dirty = true;
                            if let Some(rx) = &self.receiver {
                                rx.set_target(self.cfg.receiver.target_ms, self.cfg.receiver.adaptive);
                            }
                        }
                    });
                });
                let locked = if running { tr("已连接时不能修改", "Locked while connected") } else { "" };
                let note = if !custom { fixed } else { locked };
                f.row_note(ui, tr("设备缓冲", "Device buffer"), note, |ui| {
                    ui.add_enabled_ui(custom && !running, |ui| buffer_combo(ui, "rbuf", &mut self.cfg.receiver.buffer_frames, &mut self.dirty));
                });
                f.row_note(ui, tr("配对码", "Pairing code"), locked, |ui| {
                    ui.add_enabled_ui(!running, |ui| {
                        if ui.add(egui::TextEdit::singleline(&mut self.pin_text_r).desired_width(90.0).hint_text(tr("无", "None"))).changed() {
                            self.cfg.receiver.pin = self.pin_text_r.trim().parse().unwrap_or(0);
                            self.dirty = true;
                        }
                    });
                });
                if cfg!(windows) {
                    f.row_note(ui, tr("最小音频引擎周期", "Minimum engine period"), tr("Windows；连接前设置", "Windows; set before connecting"), |ui| {
                        ui.add_enabled_ui(!running, |ui| {
                            if k::switch(ui, &mut self.cfg.receiver.win_lowlat).changed() {
                                self.dirty = true;
                            }
                        });
                    });
                    f.row_note(
                        ui,
                        tr("独占模式输出", "Exclusive-mode output"),
                        tr("周期约 3ms；占用期间其他程序不能在这个设备上出声", "~3 ms period; other apps cannot play on this device while held"),
                        |ui| {
                            ui.add_enabled_ui(!running, |ui| {
                                if k::switch(ui, &mut self.cfg.receiver.win_exclusive)
                                    .on_hover_text(tr(
                                        "绕过 Windows 混音引擎直接写声卡，输出延迟比共享模式少约 5ms。\n占用期间其他程序（游戏、Discord）不能在这个设备上出声，\n所以只建议给 LatRelay 单独用一个输出设备时开启。打不开时会自动改用共享模式。",
                                        "Writes straight to the device, bypassing the Windows mixer: about 5 ms less output latency than shared mode.\nWhile held, other apps (games, Discord) cannot play on this device,\nso only enable it when LatRelay has an output device to itself. Falls back to shared mode if it cannot open.",
                                    ))
                                    .changed()
                                {
                                    self.dirty = true;
                                }
                            });
                        },
                    );
                }
            });
        });

        if self.receiver.is_some() {
            ui.add_space(4.0);
            k::disclosure(tr("详细统计", "Statistics")).id_salt("recv_detail").default_open(open).show_unindented(ui, |ui| {
                k::group(ui, |ui| {
                    ui.add_space(10.0);
                    self.receiver_details(ui);
                    ui.add_space(8.0);
                });
            });
        }
    }

    fn mic_mode_hint(&self, ui: &mut egui::Ui) {
        let has_virtual = self.outputs.iter().any(|(n, _)| audio::is_virtual_cable(n));
        let (lv, mut lines): (Level, Vec<&str>) = if has_virtual {
            (Level::Info, vec![tr(
                "把收到的声音输出到虚拟声卡，Discord、游戏语音、OBS 里选它的另一端当麦克风。",
                "Output received audio to a virtual cable, then pick its other end as the mic in Discord, game chat or OBS.",
            )])
        } else {
            (Level::Warn, vec![tr("没有检测到虚拟声卡，请先安装，装好后点「刷新」。", "No virtual cable found. Install one, then click Refresh.")])
        };
        if cfg!(windows) {
            lines.push(tr(
                "Windows：安装 VB-CABLE → 输出到「CABLE Input」→ 其他软件的麦克风选「CABLE Output」。",
                "Windows: install VB-CABLE → output to \"CABLE Input\" → pick \"CABLE Output\" as the mic in other apps.",
            ));
        } else {
            lines.push(tr(
                "macOS：安装 BlackHole 2ch → 输出到「BlackHole 2ch」→ 其他软件的麦克风也选「BlackHole 2ch」。",
                "macOS: install BlackHole 2ch → output to \"BlackHole 2ch\" → pick \"BlackHole 2ch\" as the mic in other apps too.",
            ));
            lines.push(tr(
                "第一次连接时 macOS 会弹出「麦克风」授权，请点「允许」，否则没有声音。",
                "On first connect macOS asks for microphone access; click Allow, or there will be no sound.",
            ));
        }
        banner(ui, lv, &lines.join("\n"));
    }

    /// 接收端告警（按严重程度排列）。
    fn receiver_alerts(&mut self, raw_peak: f32) -> Vec<(Level, String)> {
        let Some(r) = &self.receiver else { return Vec::new() };
        let st = &r.stats;
        let j = &r.jitter;
        let mut v = Vec::new();
        let state = st.state();
        let err = st.last_error.lock().unwrap().clone();
        match state {
            State::Rejected | State::Error => v.push((Level::Error, err.clone().unwrap_or_else(|| tr("连接被拒绝", "Connection rejected").into()))),
            State::Reconnecting => v.push((
                Level::Warn,
                tr("连接中断，正在自动重连…（对方是否停止了发送？）", "Connection lost, reconnecting… (did the sender stop?)").into(),
            )),
            _ => {
                if let Some(e) = &err {
                    v.push((Level::Warn, e.clone()));
                }
            }
        }
        self.health.sample(
            st.packets.load(Ordering::Relaxed),
            st.lost.load(Ordering::Relaxed),
            j.underruns.load(Ordering::Relaxed),
        );
        if state == State::Streaming {
            let (loss, unders) = self.health.last_10s();
            if loss > 1.0 {
                v.push((Level::Warn, tf!(
                    "近 10 秒丢包 {loss:.1}%：网络不稳，建议用有线，或把延迟档位调到「均衡」",
                    "{loss:.1}% packet loss in the last 10 s: unstable network. Use a wired connection or the Balanced preset"
                )));
            }
            let stall = crate::receiver::stall_advice(st, j);
            if let Some(a) = &stall {
                // 盖住了只是说明延迟为什么高；盖不住会持续断音，是警告
                v.push((if a.covered { Level::Info } else { Level::Warn }, a.message()));
            } else if unders > 0 {
                let tgt = j.target_frames.load(Ordering::Relaxed) as f64 * 1000.0
                    / st.src_rate.load(Ordering::Relaxed).max(1) as f64;
                v.push((Level::Warn, tf!(
                    "近 10 秒断音 {unders} 次，抖动缓冲现在是 {tgt:.1} ms",
                    "{unders} dropout(s) in the last 10 s; jitter buffer is now {tgt:.1} ms"
                )));
            }
            let avg = st.est_avg_us.load(Ordering::Relaxed) as f64 / 1000.0;
            // 卡顿提示已经解释了延迟为什么高，不重复
            if avg > 30.0 && stall.is_none() {
                v.push((Level::Warn, tf!(
                    "延迟偏高（平均 {avg:.0} ms）：检查是否开了 AI 降噪、网络是否为 Wi-Fi",
                    "High latency (avg {avg:.0} ms): check whether AI noise suppression is on or the network is Wi-Fi"
                )));
            }
            let ab = st.auto_buffer.load(Ordering::Relaxed);
            if ab > 0 {
                v.push((Level::Info, tf!(
                    "输出设备多次超时（xrun），缓冲已自动加大到 {ab} 帧",
                    "Output device had repeated xruns; buffer auto-increased to {ab} frames"
                )));
            }
            if raw_peak < 3e-4 && !self.cfg.recv_muted {
                let t = *self.recv_silent_since.get_or_insert_with(Instant::now);
                if t.elapsed() > Duration::from_secs(5) {
                    v.push((Level::Info, tr(
                            "收到的一直是静音：对方可能没在播放声音，或选错了音源",
                            "Receiving only silence: the sender may not be playing anything, or chose the wrong source",
                        )
                        .into()));
                }
            } else {
                self.recv_silent_since = None;
            }
        }
        v
    }

    fn receiver_details(&mut self, ui: &mut egui::Ui) {
        let Some(r) = &self.receiver else { return };
        let st = &r.stats;
        let j = &r.jitter;
        let lat = receiver::latency(st, j);
        ui.horizontal(|ui| {
            ui.label(k::semibold(tr("延迟构成", "Latency breakdown"), 12.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new(tf!("合计 {:.1} ms", "Total {:.1} ms", lat.total())).size(12.0));
            });
        });
        latency_bar(ui, &lat);
        ui.add_space(6.0);
        let src_rate = st.src_rate.load(Ordering::Relaxed).max(1) as f64;
        let fms = |f: u32| f as f64 * 1000.0 / src_rate;
        let pk = st.packets.load(Ordering::Relaxed);
        let lost = st.lost.load(Ordering::Relaxed);
        let bytes = st.bytes.load(Ordering::Relaxed);
        let (lb, lt, rate) = self.last_bytes;
        let dt = lt.elapsed().as_secs_f64();
        let kbps = if dt >= 1.0 {
            let r = bytes.saturating_sub(lb) as f64 * 8.0 / dt / 1000.0;
            self.last_bytes = (bytes, Instant::now(), r);
            r
        } else {
            rate
        };
        egui::Grid::new("recv_det_g").num_columns(4).spacing([18.0, 6.0]).show(ui, |ui| {
            kv(ui, tr("网络往返", "Network RTT"), tf!("{:.2} ms（最小 {:.2}）", "{:.2} ms (min {:.2})", st.rtt_us.load(Ordering::Relaxed) as f64 / 1000.0, st.rtt_min_us.load(Ordering::Relaxed).min(999_999) as f64 / 1000.0));
            kv(ui, tr("到达抖动", "Arrival jitter"), format!("{:.2} ms", st.jitter_us.load(Ordering::Relaxed) as f64 / 1000.0));
            ui.end_row();
            kv(ui, tr("抖动缓冲", "Jitter buffer"), tf!("{:.1} ms（目标 {:.1}）", "{:.1} ms (target {:.1})", fms(j.fill_frames.load(Ordering::Relaxed)), fms(j.target_frames.load(Ordering::Relaxed))));
            kv(ui, tr("输出设备", "Output device"), tf!("{:.2} ms（回调 {} 帧）", "{:.2} ms (callback {} frames)", lat.output, j.callback_frames.load(Ordering::Relaxed)));
            ui.end_row();
            kv(ui, tr("丢包", "Packet loss"), tf!("{} （{:.2}%）", "{} ({:.2}%)", lost, if pk + lost > 0 { lost as f64 * 100.0 / (pk + lost) as f64 } else { 0.0 }));
            kv(ui, tr("乱序/迟到", "Late / reordered"), st.late.load(Ordering::Relaxed).to_string());
            ui.end_row();
            kv(ui, tr("断音", "Dropouts"), tf!("{}（设备 xrun {}）", "{} (device xruns {})", j.underruns.load(Ordering::Relaxed), st.device_xruns.load(Ordering::Relaxed)));
            kv(ui, tr("时钟漂移", "Clock drift"), format!("{:+.0} ppm", j.drift_ppm()));
            ui.end_row();
            kv(ui, tr("码率", "Bitrate"), format!("{kbps:.0} kbps"));
            kv(
                ui,
                tr("格式", "Format"),
                format!(
                    "{}Hz/{}ch → {}Hz/{}ch",
                    st.src_rate.load(Ordering::Relaxed),
                    st.src_ch.load(Ordering::Relaxed),
                    st.dst_rate.load(Ordering::Relaxed),
                    st.dst_ch.load(Ordering::Relaxed)
                ),
            );
            ui.end_row();
            kv(ui, tr("输出到", "Output to"), st.output_device.lock().unwrap().clone());
            kv(ui, tr("每包", "Per packet"), tf!("{} 帧", "{} frames", st.packet_frames.load(Ordering::Relaxed)));
            ui.end_row();
        });
        if let Some(e) = st.engine.lock().unwrap().as_ref() {
            ui.label(tf!("Windows 音频引擎：{e}", "Windows audio engine: {e}"));
        }
    }

    // ———————————————————————— 设置 ————————————————————————
    fn ui_settings(&mut self, ui: &mut egui::Ui) {
        let pal = k::pal(ui);
        page_title(ui, tr("设置", "Settings"), "");

        k::section(ui, tr("常规", "General"), "");
        k::group(ui, |ui| {
            let mut f = k::Form::new();
            f.row(ui, tr("设备名", "Device name"), |ui| {
                if ui
                    .add(egui::TextEdit::singleline(&mut self.cfg.device_name).desired_width(220.0))
                    .on_hover_text(tr("在其他设备上显示的名字", "Name shown on other devices"))
                    .changed()
                {
                    self.dirty = true;
                }
            });
            f.row(ui, "语言 / Language", |ui| {
                use crate::i18n::Language;
                if k::segmented(ui, &mut self.cfg.language, &[(Language::Auto, tr("跟随系统", "System")), (Language::Zh, "中文"), (Language::En, "English")]) {
                    crate::i18n::set(self.cfg.language);
                    // 托盘菜单文字马上跟着换
                    self.last_tray_update = Instant::now() - Duration::from_secs(1);
                    self.dirty = true;
                }
            });
            f.row(ui, tr("外观", "Appearance"), |ui| {
                if k::segmented(ui, &mut self.cfg.dark, &[(false, tr("浅色", "Light")), (true, tr("深色", "Dark"))]) {
                    apply_theme(ui.ctx(), self.cfg.dark);
                    self.dirty = true;
                }
            });
        });

        k::section(ui, tr("启动与窗口", "Startup & window"), "");
        k::group(ui, |ui| {
            let mut f = k::Form::new();
            f.row(ui, tr("登录系统时自动启动（最小化）", "Launch at login (minimized)"), |ui| {
                let mut li = self.login_item;
                if k::switch(ui, &mut li).changed() {
                    match crate::autostart::set_enabled(li) {
                        Ok(()) => self.login_item = crate::autostart::is_enabled(),
                        Err(e) => self.error = Some(format!("{e:#}")),
                    }
                }
            });
            if TRAY_SUPPORTED {
                let label = if cfg!(target_os = "macos") {
                    tr("在菜单栏显示图标", "Show icon in menu bar")
                } else {
                    tr("在任务栏通知区显示图标", "Show icon in notification area")
                };
                f.row(ui, label, |ui| {
                    if k::switch(ui, &mut self.cfg.tray)
                        .on_hover_text(tr("从图标菜单可以开始/停止发送、连接/断开、静音、退出，不用打开窗口", "Start/stop sending, connect/disconnect, mute or quit from the icon menu without opening the window"))
                        .changed()
                    {
                        let (ctx, on) = (ui.ctx().clone(), self.cfg.tray);
                        self.set_tray(&ctx, on);
                        self.dirty = true;
                    }
                });
            }
            let bg = if self.cfg.tray && TRAY_SUPPORTED { tr("隐藏到图标", "Hide to icon") } else { tr("最小化", "Minimize") };
            let start_t = tf!("启动时{bg}", "{bg} on launch");
            let close_t = tf!("关闭窗口时{bg}", "{bg} when closing the window");
            let close_note = tr("继续在后台运行，用「退出」才真正退出", "Keeps running; use Quit to exit");
            for (v, t, note) in [
                (&mut self.cfg.auto_send, tr("启动后自动开始发送", "Start sending on launch"), ""),
                (&mut self.cfg.auto_connect, tr("启动后自动连接上次的发送端", "Connect to last sender on launch"), ""),
                (&mut self.cfg.start_minimized, start_t.as_str(), ""),
                (&mut self.cfg.close_to_minimize, close_t.as_str(), close_note),
            ] {
                f.row_note(ui, t, note, |ui| {
                    if k::switch(ui, v).changed() {
                        self.dirty = true;
                    }
                });
            }
        });

        #[cfg(target_os = "macos")]
        self.awdl_card(ui);

        k::section(ui, tr("关于与更新", "About & updates"), "");
        let state = self.update.lock().unwrap().clone();
        let has_source = !self.update_source().is_empty();
        k::group(ui, |ui| {
            let mut f = k::Form::new();
            f.row(ui, tr("版本", "Version"), |ui| {
                ui.label(
                    RichText::new(tf!("{}（协议 v{}）", "{} (protocol v{})", env!("CARGO_PKG_VERSION"), protocol::VERSION))
                        .size(13.0)
                        .color(pal.secondary),
                );
            });
            f.row(ui, tr("更新源", "Update source"), |ui| {
                let hint = match crate::update::default_source() {
                    "" => tr("github:用户名/仓库名 或 https://…/latest.json", "github:user/repo or https://…/latest.json").to_string(),
                    d => d.to_string(),
                };
                if ui
                    .add(egui::TextEdit::singleline(&mut self.cfg.update_source).hint_text(hint).desired_width(300.0))
                    .on_hover_text(tr(
                        "GitHub 发布页写 github:用户名/仓库名；也可以填一个返回 {\"version\",\"url\",\"notes\"} 的地址",
                        "For GitHub releases use github:user/repo, or a URL that returns {\"version\",\"url\",\"notes\"}",
                    ))
                    .changed()
                {
                    self.dirty = true;
                }
            });
            f.row(ui, tr("启动时自动检查", "Check on launch"), |ui| {
                if k::switch(ui, &mut self.cfg.update_auto).changed() {
                    self.dirty = true;
                }
            });
            f.row(ui, tr("检查更新", "Check for updates"), |ui| {
                let busy = state == UpdateState::Checking;
                if ui.add_enabled_ui(has_source && !busy, |ui| k::push_small(ui, tr("立即检查", "Check now"))).inner.clicked() {
                    let ctx = ui.ctx().clone();
                    self.check_update(&ctx);
                }
                match &state {
                    UpdateState::Idle if !has_source => {
                        ui.label(RichText::new(tr("先填写更新源", "Enter an update source first")).size(12.0).color(pal.secondary));
                    }
                    UpdateState::Idle => {}
                    UpdateState::Checking => {
                        ui.label(RichText::new(tr("正在检查…", "Checking…")).size(12.0).color(pal.secondary));
                        ui.spinner();
                    }
                    UpdateState::Done(Ok(crate::update::Outcome::UpToDate { latest })) => {
                        ui.label(RichText::new(tf!("已是最新（最新版本 {latest}）", "Up to date (latest {latest})")).size(12.0).color(pal.green));
                    }
                    UpdateState::Done(Ok(crate::update::Outcome::Available { version, url, .. })) => {
                        if !url.is_empty() && k::push_small(ui, tr("打开下载页", "Open download page")).clicked() {
                            if let Err(e) = crate::update::open_url(url) {
                                self.error = Some(format!("{e:#}"));
                            }
                        }
                        ui.label(k::semibold(tf!("发现新版本 {version}", "New version {version} available"), 12.0).color(pal.accent));
                    }
                    UpdateState::Done(Err(e)) => {
                        ui.add(egui::Label::new(RichText::new(e).size(12.0).color(pal.red)).truncate()).on_hover_text(e);
                    }
                }
            });
            if let UpdateState::Done(Ok(crate::update::Outcome::Available { notes, .. })) = &state
                && !notes.trim().is_empty()
            {
                f.full(ui, |ui| {
                    ui.add(egui::Label::new(RichText::new(notes.trim()).size(12.0).color(pal.secondary)).wrap());
                });
            }
            if let Some((name, ver)) = self.newer_peer() {
                f.full(ui, |ui| {
                    banner(ui, Level::Info, &tf!(
                        "局域网里的「{name}」运行的是 {ver}，比本机的 {} 新",
                        "\"{name}\" on the LAN runs {ver}, newer than this device's {}",
                        crate::update::CURRENT
                    ));
                });
            }
            let path = config::path().map(|p| p.display().to_string()).unwrap_or_default();
            f.row(ui, tr("配置文件", "Config file"), |ui| {
                ui.add(egui::Label::new(RichText::new(&path).size(11.0).color(pal.secondary)).truncate()).on_hover_text(&path);
            });
        });

        ui.add_space(10.0);
        let open = self.preview.as_ref().is_some_and(|p| p.open);
        k::disclosure(tr("低延迟小贴士", "Low-latency tips")).id_salt("tips").default_open(open).show_unindented(ui, |ui| {
            k::group(ui, |ui| {
                ui.add_space(8.0);
                for t in [
                    tr("尽量用有线网络；Wi-Fi 选 5GHz/6GHz，并关闭网卡节能。", "Use a wired network if you can; on Wi-Fi use 5/6 GHz and turn off adapter power saving."),
                    tr("macOS 用 Wi-Fi 时，隔空投送/接力（AWDL）会造成周期性卡顿，传输时可暂时关闭。", "On macOS Wi-Fi, AirDrop/Handoff (AWDL) causes periodic stutter; turn them off while streaming."),
                    tr("两端采样率一致（都设为 48kHz）可以省去重采样。", "Matching sample rates on both ends (both 48 kHz) avoids resampling."),
                    tr("Windows 保持「最小音频引擎周期」开启，可把系统音频周期从 10ms 降到约 2.7ms。", "On Windows keep \"Minimum audio engine period\" on to cut the system audio period from 10 ms to about 2.7 ms."),
                    tr("AI 降噪会增加 10ms 延迟；对延迟敏感时用噪声门。", "AI noise suppression adds 10 ms; use the noise gate when latency matters."),
                    tr("不需要界面时可用命令行版本（latrelay send / latrelay recv），开销更低。", "If you don't need the GUI, the command line (latrelay send / latrelay recv) has lower overhead."),
                ] {
                    ui.horizontal_top(|ui| {
                        ui.label(RichText::new("•").size(12.0).color(pal.secondary));
                        ui.add(egui::Label::new(RichText::new(t).size(12.0).color(pal.label)).wrap());
                    });
                }
                ui.add_space(8.0);
            });
        });
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        let p = k::pal(ui);
        drag_strip(ui, TITLEBAR_H + 6.0);
        ui.horizontal(|ui| {
            ui.add_space(6.0);
            ui.vertical(|ui| {
                ui.label(k::semibold("LatRelay", 15.0).color(p.label));
                ui.add_space(-3.0);
                ui.label(RichText::new(tr("低延迟音频中继", "Low-latency audio relay")).size(11.0).color(p.secondary));
            });
        });
        ui.add_space(12.0);
        let items = [
            (k::Icon::Send, p.accent, tr("发送", "Send"), self.sender.is_some()),
            (k::Icon::Receive, p.orange, tr("接收", "Receive"), self.receiver.is_some()),
            (k::Icon::Settings, p.gray, tr("设置", "Settings"), false),
        ];
        ui.spacing_mut().item_spacing.y = 2.0;
        for (i, (icon, color, t, run)) in items.into_iter().enumerate() {
            if k::sidebar_item(ui, self.cfg.tab == i as u8, icon, color, t, run) {
                self.cfg.tab = i as u8;
                self.dirty = true;
            }
        }
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.add_space(6.0);
                ui.label(RichText::new(format!("v{}", env!("CARGO_PKG_VERSION"))).size(11.0).color(p.tertiary));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(egui::Button::new(RichText::new(tr("退出", "Quit")).size(12.0)).corner_radius(egui::CornerRadius::same(6)))
                        .clicked()
                    {
                        self.quitting = true;
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                });
            });
            let has_update = matches!(&*self.update.lock().unwrap(), UpdateState::Done(Ok(crate::update::Outcome::Available { .. })));
            if has_update {
                ui.horizontal(|ui| {
                    ui.add_space(6.0);
                    if ui.link(RichText::new(tr("有新版本", "Update available")).color(p.accent).size(11.0)).clicked() {
                        self.cfg.tab = 2;
                    }
                });
            }
            ui.horizontal(|ui| {
                ui.add_space(6.0);
                ui.label(RichText::new(&self.cfg.device_name).size(11.0).color(p.secondary));
            });
        });
    }
}

/// 窗口顶部一条可拖动的空白（标题栏透明后，靠它拖动窗口；双击缩放）。
fn drag_strip(ui: &mut egui::Ui, h: f32) {
    let (_, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), h), egui::Sense::click_and_drag());
    if TITLEBAR_H > 0.0 {
        if resp.drag_started_by(egui::PointerButton::Primary) {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        if resp.double_clicked() {
            let max = ui.ctx().input(|i| i.viewport().maximized.unwrap_or(false));
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Maximized(!max));
        }
    }
}

// ———————————————————————— 组件 ————————————————————————

fn page_title(ui: &mut egui::Ui, title: &str, sub: &str) {
    let p = k::pal(ui);
    ui.label(k::semibold(title, 22.0).color(p.label));
    if !sub.is_empty() {
        ui.add_space(-2.0);
        ui.label(RichText::new(sub).size(12.0).color(p.secondary));
    }
    ui.add_space(4.0);
}

fn status_chip(ui: &mut egui::Ui, color: Color32, text: &str) {
    k::status_dot(ui, color, text);
}

/// 状态区的主按钮：开始 = 强调色，停止 = 红色。
fn primary_button(ui: &mut egui::Ui, text: &str, color: Color32) -> egui::Response {
    let fill = if color == RED { k::pal(ui).red } else { k::pal(ui).accent };
    ui.add(
        egui::Button::new(RichText::new(text).size(13.0).color(Color32::WHITE))
            .fill(fill)
            .stroke(egui::Stroke::NONE)
            .corner_radius(egui::CornerRadius::same(7))
            .min_size(egui::vec2(104.0, 30.0)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn banner(ui: &mut egui::Ui, lv: Level, text: &str) {
    let tone = match lv {
        Level::Info => k::Tone::Info,
        Level::Warn => k::Tone::Warn,
        Level::Error => k::Tone::Error,
    };
    k::notice(ui, tone, text);
}

fn preset_combo(ui: &mut egui::Ui, id: &str, v: &mut LatencyPreset) -> bool {
    let mut changed = false;
    k::popup(id, 200.0, v.label()).show_ui(ui, |ui| {
        for p in LatencyPreset::ALL {
            changed |= ui.selectable_value(v, p, p.label()).changed();
        }
    });
    changed
}

fn kv(ui: &mut egui::Ui, key: &str, v: String) {
    let p = k::pal(ui);
    ui.label(RichText::new(key).size(12.0).color(p.secondary));
    ui.label(RichText::new(v).size(12.0).color(p.label));
}

fn fmt_secs(s: u64) -> String {
    if s < 60 {
        tf!("{s} 秒", "{s}s")
    } else if s < 3600 {
        tf!("{} 分 {} 秒", "{}m {}s", s / 60, s % 60)
    } else {
        tf!("{} 小时 {} 分", "{}h {}m", s / 3600, (s % 3600) / 60)
    }
}

/// 延迟构成的分段条：发送 / 网络 / 缓冲 / 输出。
fn latency_bar(ui: &mut egui::Ui, lat: &receiver::Latency) {
    let parts = [
        (tr("发送端", "Sender"), lat.send, BLUE),
        (tr("网络", "Network"), lat.net, PURPLE),
        (tr("抖动缓冲", "Jitter buffer"), lat.buffer, AMBER),
        (tr("输出设备", "Output"), lat.output, GREEN),
    ];
    let total = lat.total().max(0.01);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 8.0), egui::Sense::hover());
    let pal = k::pal(ui);
    let p = ui.painter();
    p.rect_filled(rect, 4.0, pal.separator);
    // 每段之间留 2px 缝，整条两端圆角
    let mut x = rect.left();
    for (_, v, c) in parts {
        let w = (v / total) as f32 * rect.width();
        if w > 2.5 {
            p.rect_filled(egui::Rect::from_min_size(egui::pos2(x, rect.top()), egui::vec2(w - 2.0, rect.height())), 4.0, c);
        }
        x += w;
    }
    ui.add_space(2.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for (n, v, c) in parts {
            let (r, _) = ui.allocate_exact_size(egui::vec2(8.0, 14.0), egui::Sense::hover());
            ui.painter().circle_filled(r.center(), 3.5, c);
            ui.label(RichText::new(n).size(11.0).color(pal.secondary));
            ui.label(RichText::new(format!("{v:.2} ms")).size(11.0).color(pal.label));
            ui.add_space(8.0);
        }
    });
}

fn pin_str(p: u32) -> String {
    if p == 0 { String::new() } else { p.to_string() }
}

fn buffer_combo(ui: &mut egui::Ui, id: &str, v: &mut u32, dirty: &mut bool) {
    let label = |f: u32| {
        if f == 0 {
            tr("设备默认", "Device default").to_string()
        } else {
            tf!("{f} 帧（{:.2} ms）", "{f} frames ({:.2} ms)", f as f64 / 48.0)
        }
    };
    k::popup(id, 170.0, label(*v)).show_ui(ui, |ui| {
        for f in [16u32, 32, 64, 128, 256, 512, 0] {
            if ui.selectable_value(v, f, label(f)).changed() {
                *dirty = true;
            }
        }
    });
}

fn level_meter(ui: &mut egui::Ui, peak: f32) {
    let db = 20.0 * peak.max(1e-5).log10();
    let frac = ((db + 60.0) / 60.0).clamp(0.0, 1.0);
    let p = k::pal(ui);
    ui.horizontal(|ui| {
        let w = (ui.available_width() - 90.0).max(80.0);
        k::capsule_bar(ui, frac, if db > -3.0 { p.orange } else { p.green }, w);
        let t = if peak < 1e-5 { tr("静音", "Silent").to_string() } else { format!("{db:.0} dB") };
        ui.label(RichText::new(t).size(11.0).color(p.secondary).monospace());
    });
}

#[cfg(target_os = "macos")]
impl App {
    /// 收密码框的结果；每秒刷新一次 awdl0 状态，并确认守护还在。
    fn awdl_poll(&mut self, ctx: &egui::Context) {
        use crate::awdl::StartError;
        let a = &mut self.awdl;
        if let Some(rx) = &a.pending {
            match rx.try_recv() {
                Ok(r) => {
                    a.pending = None;
                    a.polled = None;
                    match r {
                        Ok(g) => {
                            a.guard = Some(g);
                            a.started = Some(Instant::now());
                            a.note = None;
                        }
                        Err(StartError::Cancelled) => {
                            // 在密码框点了取消：当作不想要，记住，下次启动不再弹
                            a.note = None;
                            self.cfg.awdl_off = false;
                            self.save();
                            return;
                        }
                        Err(StartError::Failed(e)) => {
                            a.note = Some((Level::Warn, tf!("没能关闭 AWDL：{e}", "Could not turn off AWDL: {e}")))
                        }
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => a.pending = None,
            }
        }
        if a.polled.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            a.polled = Some(Instant::now());
            a.up = crate::awdl::is_up();
            // 守护自己退出了（例如睡眠唤醒后心跳超时），它退出时已经恢复了 AWDL
            if a.guard.is_some() && a.started.is_some_and(|t| t.elapsed() > Duration::from_secs(3)) && !crate::awdl::guard_running() {
                a.guard = None;
                a.note = Some((Level::Warn, tr(
                    "关闭 AWDL 的后台进程已经退出（可能是电脑睡眠过），AWDL 已恢复；需要的话重新勾选。",
                    "The helper that keeps AWDL off has exited (perhaps the Mac slept) and AWDL is back on; tick the box again if needed.",
                ).into()));
            }
        }
        if a.guard.is_some() || a.pending.is_some() || a.restoring.is_some_and(|t| t.elapsed() < Duration::from_secs(3)) {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
    }

    fn awdl_card(&mut self, ui: &mut egui::Ui) {
        if self.awdl.polled.is_none() {
            self.awdl.up = crate::awdl::is_up();
            self.awdl.polled = Some(Instant::now());
        }
        let Some(up) = self.awdl.up else { return };
        k::section(ui, tr("网络", "Network"), "");
        let mut toggled = None;
        let pref = self.cfg.awdl_off;
        k::group(ui, |ui| {
            let a = &mut self.awdl;
            let busy = a.pending.is_some();
            // 设置开着且 AWDL 本来就关着（没必要弹密码框）时也显示为开
            let mut on = a.guard.is_some() || busy || (pref && !up);
            let status = if busy {
                tr("等待输入管理员密码…", "Waiting for the administrator password…").to_string()
            } else {
                let restoring = a.restoring.is_some_and(|t| t.elapsed() < Duration::from_secs(3));
                match (a.guard.is_some(), up) {
                    (false, false) if restoring => tr("正在恢复 AWDL…", "Restoring AWDL…").into(),
                    (true, false) => tr("AWDL 已关闭；退出 LatRelay 后自动恢复。", "AWDL is off; it comes back when LatRelay quits.").into(),
                    (true, true) => tr("正在关闭 AWDL…", "Turning AWDL off…").into(),
                    (false, true) => tr("减少 Wi-Fi 周期性卡顿；AWDL 现在开着。", "Fewer periodic Wi-Fi stalls; AWDL is currently on.").into(),
                    (false, false) if pref => tr("AWDL 现在是关着的；下次启动时如果开着，LatRelay 会把它关掉。", "AWDL is currently off; LatRelay turns it off at launch if needed.").into(),
                    (false, false) => tr("AWDL 现在是关着的（不是 LatRelay 关的）。", "AWDL is currently off (not by LatRelay).").into(),
                }
            };
            let mut changed = false;
            let mut f = k::Form::new();
            f.row_note(ui, tr("LatRelay 运行期间关闭 AWDL", "Turn off AWDL while LatRelay runs"), &status, |ui| {
                let r = ui.add_enabled_ui(!busy, |ui| k::switch(ui, &mut on)).inner.on_hover_text(tr(
                    "AWDL 是隔空投送、接力、随航等用的点对点 Wi-Fi，它会周期性切换信道，造成每 0.5 秒左右一次、最长约 70 ms 的卡顿。\n关闭期间隔空投送、无线随航、点对点隔空播放可能用不了，接力 / 通用剪贴板 / 通用控制可能不稳定；普通上网、局域网、蓝牙不受影响。\n默认开启：每次启动时如果 AWDL 开着，会要一次管理员密码；在密码框点取消就关掉这个开关。LatRelay 退出（包括崩溃）后会自动恢复。",
                    "AWDL is the peer-to-peer Wi-Fi used by AirDrop, Handoff, Sidecar and more. It hops channels periodically, causing stalls of up to ~70 ms about every 0.5 s.\nWhile it is off, AirDrop, wireless Sidecar and peer-to-peer AirPlay may not work, and Handoff / Universal Clipboard / Universal Control may be unreliable. Normal Wi-Fi, LAN and Bluetooth are unaffected.\nOn by default: if AWDL is on at launch, LatRelay asks for an administrator password; cancelling turns this switch off. Restored automatically when LatRelay quits (even if it crashes).",
                ));
                changed = r.changed();
            });
            if changed && !on {
                if a.guard.take().is_some() {
                    a.restoring = Some(Instant::now());
                }
                a.polled = None;
            }
            if let Some((lv, msg)) = a.note.clone() {
                f.full(ui, |ui| banner(ui, lv, &msg));
            }
            toggled = changed.then_some(on);
        });
        if let Some(on) = toggled {
            self.cfg.awdl_off = on;
            self.save();
            if on {
                self.awdl_start(ui.ctx());
            }
        }
    }

    /// 在后台线程弹管理员密码框并启动守护；结果由 awdl_poll 收。
    fn awdl_start(&mut self, ctx: &egui::Context) {
        if self.awdl.guard.is_some() || self.awdl.pending.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(crate::awdl::Guard::start());
            ctx.request_repaint();
        });
        self.awdl.pending = Some(rx);
        self.awdl.note = None;
    }
}

impl eframe::App for App {
    /// 每帧之前、以及窗口隐藏时有人 request_repaint 都会调用：托盘命令在这里处理。
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_tray(ctx);
        #[cfg(target_os = "macos")]
        self.awdl_poll(ctx);
        if self.hidden && self.tray.is_some() && (self.sender.is_some() || self.receiver.is_some()) {
            // 隐藏时 ui() 不跑：每秒醒一次，刷新托盘上的状态
            ctx.request_repaint_after(Duration::from_secs(1));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if let Some(path) = self.preview.as_ref().and_then(|p| p.shot.clone()) {
            if !self.shot_sent && ctx.input(|i| i.time) > 1.5 {
                self.shot_sent = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::ScreenshotCallback::new(move |img| {
                    let mut out = format!("{} {}\n", img.size[0], img.size[1]).into_bytes();
                    out.extend(img.pixels.iter().flat_map(|c| c.to_array()));
                    let _ = std::fs::write(&path, out);
                    std::process::exit(0);
                })));
            }
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        if self.minimize_pending {
            self.minimize_pending = false;
            self.to_background(&ctx);
        }
        if ctx.input(|i| i.viewport().close_requested()) && self.cfg.close_to_minimize && !self.quitting {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.to_background(&ctx);
        }
        // 只在接收页、未连接时每 3 秒自动搜索一次
        if self.cfg.tab == 1 && self.receiver.is_none() && self.last_scan.elapsed() > Duration::from_secs(3) {
            self.scan(&ctx);
        }

        let pal = k::pal(ui);
        egui::Panel::left("nav")
            .exact_size(190.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(
                egui::Frame::new()
                    .fill(pal.sidebar)
                    .inner_margin(egui::Margin { left: 10, right: 10, top: 0, bottom: 0 }),
            )
            .show(ui, |ui| {
                // 自己画一条细分隔线（egui 自带的在浅色下太重）
                let r = ui.max_rect();
                ui.painter().vline(r.right() + 10.0, r.y_range().expand(40.0), egui::Stroke::new(1.0, pal.separator));
                self.sidebar(ui)
            });

        egui::CentralPanel::default().frame(egui::Frame::new().fill(pal.window)).show(ui, |ui| {
            drag_strip(ui, TITLEBAR_H.max(12.0));
            if let Some(e) = self.error.clone() {
                egui::Frame::new().inner_margin(egui::Margin { left: 24, right: 24, top: 0, bottom: 6 }).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let w = (ui.available_width() - 70.0).max(120.0);
                        ui.allocate_ui(egui::vec2(w, 0.0), |ui| k::notice(ui, k::Tone::Error, &e));
                        if k::push_small(ui, tr("关闭", "Close")).clicked() {
                            self.error = None;
                        }
                    });
                });
            }
            let mut sa = egui::ScrollArea::vertical().auto_shrink([false; 2]);
            if let Some(p) = &self.preview
                && self.preview_frames < 5
            {
                self.preview_frames += 1;
                sa = sa.vertical_scroll_offset(p.scroll);
            }
            sa.show(ui, |ui| {
                // 不能直接 set_max_width(…)：它会把内容区撑得比窗口还宽
                let w = (ui.available_width() - 48.0).min(640.0);
                ui.horizontal_top(|ui| {
                ui.add_space(24.0);
                ui.vertical(|ui| {
                ui.set_width(w);
                match self.cfg.tab {
                    0 => self.ui_sender(ui),
                    1 => self.ui_receiver(ui),
                    _ => self.ui_settings(ui),
                }
                ui.add_space(24.0);
                });
                });
            });
        });

        if self.sender.is_some() || self.receiver.is_some() {
            ctx.request_repaint_after(Duration::from_millis(250));
        } else if self.cfg.tab == 1 {
            ctx.request_repaint_after(Duration::from_secs(3));
        }
        if self.dirty {
            self.save();
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save();
        // 写停止文件：守护 1 秒内恢复 AWDL（就算这里没执行到，进程没了守护也会自己恢复）
        #[cfg(target_os = "macos")]
        {
            self.awdl.guard = None;
        }
        self.sender = None;
        self.receiver = None;
    }
}
