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
use eframe::egui::{self, Color32, RichText};
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const GREEN: Color32 = Color32::from_rgb(70, 190, 110);
const AMBER: Color32 = Color32::from_rgb(230, 170, 60);
const RED: Color32 = Color32::from_rgb(230, 90, 80);
const TRAY_SUPPORTED: bool = cfg!(any(target_os = "macos", windows));
const BLUE: Color32 = Color32::from_rgb(80, 150, 240);
const PURPLE: Color32 = Color32::from_rgb(160, 110, 230);

pub fn run(minimized: bool) -> anyhow::Result<()> {
    let cfg = config::load();
    crate::i18n::set(cfg.language);
    // 有托盘时"启动时最小化"= 直接隐藏到托盘，不闪一下窗口
    let start_hidden = (minimized || cfg.start_minimized) && cfg.tray && TRAY_SUPPORTED;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(tr("LatRelay 低延迟音频中继", "LatRelay - Low-Latency Audio Relay"))
            .with_inner_size([780.0, 720.0])
            .with_min_inner_size([660.0, 520.0])
            .with_icon(crate::tray::window_icon())
            .with_visible(!start_hidden),
        ..Default::default()
    };
    eframe::run_native(
        "LatRelay",
        options,
        Box::new(move |cc| {
            install_cjk_font(&cc.egui_ctx);
            Ok(Box::new(App::new(&cc.egui_ctx, minimized, start_hidden)))
        }),
    )
    .map_err(|e| anyhow::anyhow!(tf!("界面启动失败：{e}", "Failed to start UI: {e}")))
}

/// egui 自带字体不含中文：从系统字体中找一个加入回退链。
fn install_cjk_font(ctx: &egui::Context) {
    let candidates: &[(&str, u32)] = &[
        ("/System/Library/Fonts/Hiragino Sans GB.ttc", 0),
        ("/System/Library/Fonts/STHeiti Medium.ttc", 0),
        ("/System/Library/Fonts/PingFang.ttc", 0),
        ("/Library/Fonts/Arial Unicode.ttf", 0),
        ("/System/Library/Fonts/Supplemental/Arial Unicode.ttf", 0),
        ("C:\\Windows\\Fonts\\msyh.ttc", 0),
        ("C:\\Windows\\Fonts\\msyh.ttf", 0),
        ("C:\\Windows\\Fonts\\simhei.ttf", 0),
        ("C:\\Windows\\Fonts\\simsun.ttc", 0),
        ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 0),
    ];
    for (path, index) in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            let mut data = egui::FontData::from_owned(bytes);
            data.index = *index;
            fonts.font_data.insert("cjk".into(), Arc::new(data));
            // 比例字体把中文字体放首位：数字和汉字用同一套字形，避免"近 10 秒"这种大小/基线不一
            fonts.families.entry(egui::FontFamily::Proportional).or_default().insert(0, "cjk".into());
            fonts.families.entry(egui::FontFamily::Monospace).or_default().push("cjk".into());
            ctx.set_fonts(fonts);
            return;
        }
    }
}

fn apply_theme(ctx: &egui::Context, dark: bool) {
    ctx.set_visuals(if dark { egui::Visuals::dark() } else { egui::Visuals::light() });
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 8.0);
        s.spacing.button_padding = egui::vec2(10.0, 5.0);
        s.spacing.interact_size.y = 26.0;
        s.spacing.slider_width = 220.0;
        if let Some(f) = s.text_styles.get_mut(&egui::TextStyle::Small) {
            f.size = 12.0;
        }
    });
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
}

impl App {
    fn new(ctx: &egui::Context, minimized: bool, start_hidden: bool) -> Self {
        let mut cfg = config::load();
        cfg.apply_presets();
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
        };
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
            eprintln!("[托盘] 处理 {cmd:?}（窗口{}）", if self.hidden { "隐藏" } else { "显示" });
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
        config::save(&self.cfg);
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
        page_title(
            ui,
            tr("发送", "Send"),
            tr("把本机的声音（游戏、系统声音）或麦克风发给局域网里的其他设备", "Send this device's audio (games, system sound) or mic to other devices on the LAN"),
        );

        // ① 状态卡
        let mut toggle = false;
        let mut alerts: Vec<(Level, String)> = Vec::new();
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    if let Some(s) = &self.sender {
                        let st = &s.stats;
                        let n = st.clients.lock().unwrap().len();
                        status_chip(ui, GREEN, tr("正在发送", "Sending"));
                        let big = if n == 0 {
                            tr("等待接收端连接", "Waiting for receivers").to_string()
                        } else {
                            tf!("{n} 台设备正在收听", "{n} device(s) listening")
                        };
                        ui.label(RichText::new(big).size(24.0).strong());
                        let ips = net::display_ipv4();
                        let main = ips.first().map(|i| i.to_string()).unwrap_or_else(|| tr("未联网", "Offline").into());
                        let r = ui.label(
                            RichText::new(if ips.len() > 1 {
                                tf!("本机地址 {main}:{}　（另有 {} 个地址）", "Address {main}:{}  (+{} more)", s.port, ips.len() - 1)
                            } else {
                                tf!("本机地址 {main}:{}", "Address {main}:{}", s.port)
                            })
                            .weak(),
                        );
                        if ips.len() > 1 {
                            r.on_hover_text(tf!(
                                "所有地址（虚拟网卡 / VPN 排在后面）：\n{}",
                                "All addresses (virtual adapters / VPN last):\n{}",
                                ips.iter().map(|i| i.to_string()).collect::<Vec<_>>().join("\n")
                            ));
                        }
                    } else {
                        status_chip(ui, ui.visuals().weak_text_color(), tr("未开始", "Not started"));
                        ui.label(RichText::new(tr("选好音源后点「开始发送」", "Pick a source, then Start")).size(20.0).strong());
                        ui.label(RichText::new(tr("另一台设备打开 LatRelay → 接收，就能自动找到本机", "On another device: LatRelay → Receive")).weak());
                    }
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (t, c) = if running {
                        (tr("停止发送", "Stop sending"), RED)
                    } else {
                        (tr("开始发送", "Start sending"), GREEN)
                    };
                    if primary_button(ui, t, c).clicked() {
                        toggle = true;
                    }
                });
            });
            if let Some(s) = &self.sender {
                let st = &s.stats;
                let raw = st.take_peak();
                self.send_peak = (self.send_peak * 0.7).max(raw);
                ui.add_space(4.0);
                level_meter(ui, self.send_peak);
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

        // ② 常用设置
        card(ui, |ui| {
            card_title(
                ui,
                tr("音源与延迟", "Source & latency"),
                if running { tr("发送中不能修改，先停止发送", "Locked while sending; stop first") } else { "" },
            );
            ui.add_enabled_ui(!running, |ui| {
                egui::Grid::new("send_main").num_columns(2).max_col_width(col2_width(ui)).spacing([14.0, 10.0]).show(ui, |ui| {
                    ui.label(tr("音源", "Source"));
                    ui.horizontal(|ui| {
                        let cur = self
                            .sources
                            .iter()
                            .find(|s| s.loopback == self.cfg.sender.loopback && Some(&s.name) == self.cfg.sender.source.as_ref())
                            .map(|s| s.label())
                            .unwrap_or_else(|| {
                                if self.cfg.sender.loopback { tr("[系统声音] 默认播放设备", "[System audio] Default output").into() } else { tr("[麦克风] 默认输入设备", "[Mic] Default input").into() }
                            });
                        egui::ComboBox::from_id_salt("src").width((col2_width(ui) - 90.0).clamp(160.0, 330.0)).selected_text(cur).show_ui(ui, |ui| {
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
                        if ui.button(tr("刷新", "Refresh")).on_hover_text(tr("重新扫描音频设备", "Rescan audio devices")).clicked() {
                            self.refresh_devices();
                        }
                    });
                    ui.end_row();

                    ui.label(tr("延迟档位", "Preset"));
                    if preset_combo(ui, "spreset", &mut self.cfg.sender_preset) {
                        self.cfg.apply_presets();
                        self.dirty = true;
                    }
                    ui.end_row();
                    ui.label("");
                    let p = self.cfg.sender_preset;
                    let h = match (p.buffer_frames(), p.max_packet_ms()) {
                        (Some(b), Some(m)) => tf!(
                            "采集缓冲 {b} 帧，每包最长 {m} ms；采到多少发多少，不攒包",
                            "Capture buffer {b} frames, packets up to {m} ms; sent as captured, no batching"
                        ),
                        _ => tr("在「高级设置」里手动设置采集缓冲和每包上限", "Set capture buffer and packet limit under Advanced").into(),
                    };
                    ui.label(RichText::new(h).weak().small());
                    ui.end_row();
                });
            });
        });

        // ③ 音效（实时）
        let dsp = self.sender.as_ref().map(|s| s.dsp.clone());
        // 正在发送时的实际采样率（降噪只支持 48kHz）
        let src_rate = self.sender.as_ref().map(|s| s.stats.sample_rate.load(Ordering::Relaxed)).filter(|r| *r != 0);
        card(ui, |ui| {
            card_title(ui, tr("音量与音效", "Volume & effects"), tr("可随时调节", "Adjustable anytime"));
            // 窗口窄时滑条跟着缩短，免得把卡片撑出窗口
            ui.spacing_mut().slider_width = (col2_width(ui) - 150.0).clamp(100.0, 220.0);
            egui::Grid::new("send_fx").num_columns(2).max_col_width(col2_width(ui)).spacing([14.0, 10.0]).show(ui, |ui| {
                ui.label(tr("音量增益", "Gain"));
                ui.horizontal(|ui| {
                    if ui.add(egui::Slider::new(&mut self.cfg.sender.gain_db, -20.0..=20.0).suffix(" dB")).changed() {
                        if let Some(d) = &dsp {
                            d.set_gain_db(self.cfg.sender.gain_db);
                        }
                        self.dirty = true;
                    }
                    if ui.toggle_value(&mut self.send_muted, tr("静音", "Mute")).changed() {
                        if let Some(d) = &dsp {
                            d.muted.store(self.send_muted, Ordering::Relaxed);
                        }
                    }
                });
                ui.end_row();

                ui.label(tr("噪声门", "Noise gate"));
                ui.horizontal(|ui| {
                    if ui.checkbox(&mut self.cfg.sender.gate, "").on_hover_text(tr("低于阈值的声音（底噪、呼吸声）直接静音，零延迟", "Mutes sound below the threshold (hiss, breathing); zero latency")).changed() {
                        if let Some(d) = &dsp {
                            d.gate_enabled.store(self.cfg.sender.gate, Ordering::Relaxed);
                        }
                        self.dirty = true;
                    }
                    ui.add_enabled_ui(self.cfg.sender.gate, |ui| {
                        if ui.add(egui::Slider::new(&mut self.cfg.sender.gate_db, -80.0..=-20.0).suffix(" dB")).changed() {
                            if let Some(d) = &dsp {
                                d.set_gate_db(self.cfg.sender.gate_db);
                            }
                            self.dirty = true;
                        }
                    });
                });
                ui.end_row();

                ui.label(tr("AI 降噪", "AI denoise"));
                ui.horizontal_wrapped(|ui| {
                    if ui.checkbox(&mut self.cfg.sender.denoise, "RNNoise").changed() {
                        if let Some(d) = &dsp {
                            d.denoise_enabled.store(self.cfg.sender.denoise, Ordering::Relaxed);
                        }
                        self.dirty = true;
                    }
                    ui.label(RichText::new(tr("去键盘声、风扇声；会增加 10ms 延迟，仅 48kHz", "Removes keyboard and fan noise; adds 10 ms latency, 48 kHz only")).weak().small());
                    if self.cfg.sender.denoise && let Some(r) = src_rate.filter(|r| *r != 48000) {
                        ui.label(
                            RichText::new(tf!(
                                "当前音源是 {r} Hz，降噪没有生效（可在系统声音设置里把该设备改成 48000 Hz）",
                                "Source is {r} Hz, so denoise is inactive (set the device to 48000 Hz in system sound settings)"
                            ))
                            .color(AMBER)
                            .small(),
                        );
                    }
                });
                ui.end_row();

                // 回声消除 / 自动增益只对麦克风有意义
                if !self.cfg.sender.loopback {
                    ui.label(tr("回声消除", "Echo cancellation"));
                    ui.horizontal_wrapped(|ui| {
                        if ui.checkbox(&mut self.cfg.sender.aec, "").changed() {
                            if let Some(d) = &dsp {
                                d.aec_enabled.store(self.cfg.sender.aec, Ordering::Relaxed);
                            }
                            self.dirty = true;
                        }
                        let note = if self.cfg.sender.aec && self.receiver.is_none() {
                            RichText::new(tr("本机没在接收，暂时没有要消除的声音", "Not receiving here, nothing to cancel yet")).color(AMBER).small()
                        } else {
                            RichText::new(tr("用扬声器收听时，消掉漏进麦克风的对方声音", "Removes remote audio leaking from speakers into the mic")).weak().small()
                        };
                        ui.label(note).on_hover_text(
                            tr(
                                "只能消除本机 LatRelay 接收端正在播放的声音（例如用这台电脑既听游戏声又当麦克风）。\n其他软件播放的声音不在参考信号里，消不掉。戴耳机时不需要开。",
                                "Only cancels audio played by this device's LatRelay receiver (e.g. this PC plays game audio and is also the mic).\nSound from other apps is not in the reference signal and cannot be removed. Not needed with headphones.",
                            ),
                        );
                    });
                    ui.end_row();

                    ui.label(tr("自动增益", "Auto gain"));
                    ui.horizontal_wrapped(|ui| {
                        if ui.checkbox(&mut self.cfg.sender.agc, "").changed() {
                            if let Some(d) = &dsp {
                                d.agc_enabled.store(self.cfg.sender.agc, Ordering::Relaxed);
                            }
                            self.dirty = true;
                        }
                        ui.label(RichText::new(tr("把忽大忽小的人声拉到稳定音量", "Evens out voice volume")).weak().small());
                    });
                    ui.end_row();
                }
            });
            if self.cfg.sender.denoise || (!self.cfg.sender.loopback && (self.cfg.sender.aec || self.cfg.sender.agc)) {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(tr(
                        "降噪 / 回声消除 / 自动增益共用同一个 10ms 处理块：开几个都只多 10ms 延迟。",
                        "Noise suppression, echo cancellation and auto gain share one 10 ms block: any combination adds only 10 ms.",
                    ))
                    .weak()
                    .small(),
                );
            }
        });

        // 已连接的设备
        if let Some(s) = &self.sender {
            let clients = s.stats.clients.lock().unwrap().clone();
            if !clients.is_empty() {
                card(ui, |ui| {
                    card_title(ui, tr("正在收听的设备", "Listening devices"), "");
                    for c in clients {
                        ui.horizontal_wrapped(|ui| {
                            ui.colored_label(GREEN, "●");
                            ui.label(RichText::new(&c.name).strong());
                            ui.label(RichText::new(tf!("{}　已连接 {}", "{}  connected {}", c.addr.ip(), fmt_secs(c.since.elapsed().as_secs()))).weak());
                        });
                    }
                });
            }
        }

        // ④ 高级
        egui::CollapsingHeader::new(tr("高级设置", "Advanced")).id_salt("send_adv").default_open(false).show(ui, |ui| {
            ui.add_enabled_ui(!running, |ui| {
                egui::Grid::new("send_adv_g").num_columns(2).max_col_width(col2_width(ui)).spacing([14.0, 10.0]).show(ui, |ui| {
                    let custom = self.cfg.sender_preset == LatencyPreset::Custom;
                    ui.label(tr("设备缓冲", "Device buffer"));
                    ui.add_enabled_ui(custom, |ui| buffer_combo(ui, "sbuf", &mut self.cfg.sender.buffer_frames, &mut self.dirty));
                    ui.end_row();
                    ui.label(tr("每包上限", "Packet limit"));
                    ui.add_enabled_ui(custom, |ui| {
                        egui::ComboBox::from_id_salt("pkt").selected_text(format!("{} ms", self.cfg.sender.packet_ms)).show_ui(ui, |ui| {
                            for v in [1.0f32, 2.0, 5.0, 10.0] {
                                if ui.selectable_value(&mut self.cfg.sender.packet_ms, v, format!("{v} ms")).changed() {
                                    self.dirty = true;
                                }
                            }
                        });
                    });
                    ui.end_row();
                    if !custom {
                        ui.label("");
                        ui.label(RichText::new(tr("以上两项由延迟档位决定；选「自定义」后可修改", "Set by the latency preset; choose Custom to edit")).weak().small());
                        ui.end_row();
                    }
                    ui.label(tr("声道", "Channels"));
                    ui.horizontal(|ui| {
                        for (m, t) in [
                            (ChannelMode::Auto, tr("自动", "Auto")),
                            (ChannelMode::Mono, tr("单声道", "Mono")),
                            (ChannelMode::Stereo, tr("立体声", "Stereo")),
                        ] {
                            if ui.radio_value(&mut self.cfg.sender.channels, m, t).changed() {
                                self.dirty = true;
                            }
                        }
                    });
                    ui.end_row();
                    ui.label(tr("配对码", "Pairing code"));
                    ui.horizontal(|ui| {
                        if ui.add(egui::TextEdit::singleline(&mut self.pin_text_s).desired_width(90.0).hint_text(tr("不设置", "None"))).changed() {
                            self.cfg.sender.pin = self.pin_text_s.trim().parse().unwrap_or(0);
                            self.dirty = true;
                        }
                        ui.label(RichText::new(tr("防止局域网里其他人误连（不是加密）", "Prevents accidental connections on the LAN (not encryption)")).weak().small());
                    });
                    ui.end_row();
                    ui.label(tr("端口", "Port"));
                    if ui.add(egui::DragValue::new(&mut self.cfg.sender.port).range(1024..=65535)).changed() {
                        self.dirty = true;
                    }
                    ui.end_row();
                    ui.label(tr("测试音", "Test tone"));
                    if ui.checkbox(&mut self.cfg.sender.tone, tr("发送 440Hz 测试音代替真实声音", "Send a 440 Hz test tone instead of real audio")).changed() {
                        self.dirty = true;
                    }
                    ui.end_row();
                    if cfg!(windows) {
                        ui.label("Windows");
                        if ui
                            .checkbox(&mut self.cfg.sender.win_lowlat, tr("最小音频引擎周期（约降低 7ms）", "Minimum audio engine period (about 7 ms lower)"))
                            .on_hover_text(tr("用 IAudioClient3 把系统音频引擎周期从 10ms 降到驱动支持的最小值（通常 2.67ms）", "Uses IAudioClient3 to lower the system audio engine period from 10 ms to the driver's minimum (usually 2.67 ms)"))
                            .changed()
                        {
                            self.dirty = true;
                        }
                        ui.end_row();
                    }
                });
            });
        });

        if let Some(s) = &self.sender {
            let st = &s.stats;
            egui::CollapsingHeader::new(tr("详细信息", "Details")).id_salt("send_detail").default_open(false).show(ui, |ui| {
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
                    ui.label(tf!("Windows 音频引擎：{e}", "Windows audio engine: {e}"));
                }
            });
        }
    }

    // ———————————————————————— 接收端 ————————————————————————
    fn ui_receiver(&mut self, ui: &mut egui::Ui) {
        let running = self.receiver.is_some();
        page_title(
            ui,
            tr("接收", "Receive"),
            tr("播放另一台设备的声音，或把它当作本机的麦克风", "Play another device's audio, or use it as this device's microphone"),
        );

        // ① 状态卡
        let mut toggle = false;
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    if let Some(r) = &self.receiver {
                        let st = &r.stats;
                        let state = st.state();
                        let c = match state {
                            State::Streaming => GREEN,
                            State::Rejected | State::Error => RED,
                            _ => AMBER,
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
                                ui.label(RichText::new(format!("{est:.1}")).size(34.0).strong());
                                ui.label(RichText::new(tr("ms 端到端延迟", "ms end-to-end latency")).size(15.0));
                            });
                            ui.label(RichText::new(tf!("近 10 秒：平均 {avg:.1} ms，最大 {max:.1} ms", "Last 10 s: avg {avg:.1} ms, max {max:.1} ms")).weak());
                        } else {
                            ui.label(RichText::new(tf!("正在连接 {}", "Connecting to {}", r.server)).size(20.0).strong());
                        }
                    } else {
                        status_chip(ui, ui.visuals().weak_text_color(), tr("未连接", "Not connected"));
                        ui.label(RichText::new(tr("在下方选一个发送端，然后点「连接」", "Choose a sender below")).size(20.0).strong());
                        ui.label(RichText::new(tr("断线后会自动重连", "Reconnects automatically if dropped")).weak());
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
            if let Some(r) = &self.receiver {
                let raw = r.jitter.take_peak();
                self.recv_peak = (self.recv_peak * 0.7).max(raw);
                ui.add_space(4.0);
                level_meter(ui, self.recv_peak);
                let alerts = self.receiver_alerts(raw);
                for (lv, t) in &alerts {
                    banner(ui, *lv, t);
                }
            }
        });
        if toggle {
            if running {
                eprintln!("[界面] 断开");
                self.receiver = None;
            } else {
                eprintln!("[界面] 连接 {}", self.cfg.receiver.server);
                self.start_receiver();
            }
        }
        let running = self.receiver.is_some();

        // ② 连接设置
        card(ui, |ui| {
            card_title(
                ui,
                tr("连接", "Connection"),
                if running { tr("已连接时不能修改，先断开", "Locked while connected; disconnect first") } else { "" },
            );
            ui.add_enabled_ui(!running, |ui| {
                ui.horizontal(|ui| {
                    ui.label(tr("用途", "Mode"));
                    if ui.selectable_value(&mut self.cfg.mic_mode, false, tr("播放到耳机 / 音箱", "Play on headphones / speakers")).changed()
                        | ui.selectable_value(&mut self.cfg.mic_mode, true, tr("当作本机麦克风", "Use as microphone")).changed()
                    {
                        self.dirty = true;
                    }
                });
                if self.cfg.mic_mode {
                    self.mic_mode_hint(ui);
                }
                ui.add_space(4.0);

                if !running {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(tr("局域网里的发送端", "Senders on LAN")).strong());
                    let busy = *self.scanning.lock().unwrap();
                    if busy {
                        ui.spinner();
                    } else if ui.small_button(tr("重新搜索", "Rescan")).clicked() {
                        self.scan(ui.ctx());
                    }
                });
                let found = self.found.lock().unwrap().clone();
                if found.is_empty() {
                    ui.label(RichText::new(tr(
                        "还没找到。确认对方已点「开始发送」且在同一个局域网，或在下面手动输入地址。",
                        "None found yet. Make sure the other device clicked Start sending and is on the same LAN, or enter an address below.",
                    ))
                    .weak());
                }
                for f in &found {
                    let sel = self.cfg.receiver.server == f.addr.to_string();
                    let mut text = tf!("{}　{}　{} · {}", "{}  {}  {} · {}", f.info.name, f.addr.ip(), f.info.source, f.info.os);
                    if f.info.needs_pin {
                        text += tr("　需要配对码", "  pairing code required");
                    }
                    if ui.add_sized([ui.available_width(), 30.0], egui::Button::selectable(sel, text)).clicked() {
                        self.cfg.receiver.server = f.addr.to_string();
                        self.dirty = true;
                    }
                }
                }
                ui.add_space(4.0);
                egui::Grid::new("recv_main").num_columns(2).max_col_width(col2_width(ui)).spacing([14.0, 10.0]).show(ui, |ui| {
                    ui.label(tr("地址", "Address"));
                    if ui
                        .add(egui::TextEdit::singleline(&mut self.cfg.receiver.server).hint_text(tr("IP、IP:端口 或主机名", "IP, IP:port or hostname")).desired_width(240.0))
                        .changed()
                    {
                        self.dirty = true;
                    }
                    ui.end_row();

                    ui.label(tr("输出到", "Output"));
                    ui.horizontal(|ui| {
                        let cur = self.cfg.receiver.output.clone().unwrap_or_else(|| tr("系统默认（跟随切换）", "System default (follows changes)").into());
                        egui::ComboBox::from_id_salt("out").width((col2_width(ui) - 90.0).clamp(160.0, 300.0)).selected_text(cur).show_ui(ui, |ui| {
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
                        if ui.button(tr("刷新", "Refresh")).clicked() {
                            self.refresh_devices();
                        }
                    });
                    ui.end_row();
                });
            });
        });

        // ③ 延迟与音量（实时）
        card(ui, |ui| {
            card_title(ui, tr("延迟与音量", "Latency & volume"), tr("可随时调节", "Adjustable anytime"));
            ui.spacing_mut().slider_width = (col2_width(ui) - 150.0).clamp(100.0, 220.0);
            egui::Grid::new("recv_live").num_columns(2).max_col_width(col2_width(ui)).spacing([14.0, 10.0]).show(ui, |ui| {
                ui.label(tr("延迟档位", "Preset"));
                if preset_combo(ui, "rpreset", &mut self.cfg.preset) {
                    self.cfg.apply_presets();
                    self.dirty = true;
                    if let Some(rx) = &self.receiver {
                        rx.set_target(self.cfg.receiver.target_ms, self.cfg.receiver.adaptive);
                    }
                }
                ui.end_row();
                ui.label("");
                let mut hint = self.cfg.preset.hint().to_string();
                if running {
                    hint += tr("（设备缓冲在重新连接后生效）", " (device buffer applies after reconnecting)");
                }
                ui.label(RichText::new(hint).weak().small());
                ui.end_row();

                ui.label(tr("音量", "Volume"));
                ui.horizontal(|ui| {
                    let g = ui.add(egui::Slider::new(&mut self.cfg.receiver.gain_db, -30.0..=12.0).suffix(" dB"));
                    let m = ui.toggle_value(&mut self.cfg.recv_muted, tr("静音", "Mute"));
                    if g.changed() || m.changed() {
                        self.dirty = true;
                        if let Some(rx) = &self.receiver {
                            rx.jitter.set_gain(self.recv_gain());
                        }
                    }
                });
                ui.end_row();
            });
        });

        // ④ 高级
        egui::CollapsingHeader::new(tr("高级设置", "Advanced")).id_salt("recv_adv").default_open(false).show(ui, |ui| {
            let custom = self.cfg.preset == LatencyPreset::Custom;
            egui::Grid::new("recv_adv_g").num_columns(2).max_col_width(col2_width(ui)).spacing([14.0, 10.0]).show(ui, |ui| {
                ui.label(tr("抖动缓冲", "Jitter buffer"));
                let r = ui.add_enabled(
                    custom,
                    egui::Slider::new(&mut self.cfg.receiver.target_ms, 0.5..=50.0).suffix(" ms").logarithmic(true),
                );
                if r.changed() {
                    self.dirty = true;
                    if let Some(rx) = &self.receiver {
                        rx.set_target(self.cfg.receiver.target_ms, self.cfg.receiver.adaptive);
                    }
                }
                ui.end_row();
                ui.add_enabled_ui(!running, |ui| ui.label(tr("设备缓冲", "Device buffer")));
                ui.add_enabled_ui(custom && !running, |ui| buffer_combo(ui, "rbuf", &mut self.cfg.receiver.buffer_frames, &mut self.dirty));
                ui.end_row();
                if !custom {
                    ui.label("");
                    ui.label(RichText::new(tr("以上两项由延迟档位决定；选「自定义」后可修改", "Set by the latency preset; choose Custom to edit")).weak().small());
                    ui.end_row();
                }
                ui.add_enabled_ui(!running, |ui| ui.label(tr("配对码", "Pairing code")));
                ui.add_enabled_ui(!running, |ui| {
                    if ui.add(egui::TextEdit::singleline(&mut self.pin_text_r).desired_width(90.0).hint_text(tr("无", "None"))).changed() {
                        self.cfg.receiver.pin = self.pin_text_r.trim().parse().unwrap_or(0);
                        self.dirty = true;
                    }
                });
                ui.end_row();
                if cfg!(windows) {
                    ui.label("Windows");
                    ui.add_enabled_ui(!running, |ui| {
                        ui.vertical(|ui| {
                            if ui.checkbox(&mut self.cfg.receiver.win_lowlat, tr("最小音频引擎周期", "Minimum audio engine period")).changed() {
                                self.dirty = true;
                            }
                            if ui
                                .checkbox(&mut self.cfg.receiver.win_exclusive, tr("独占模式输出（周期约 3ms）", "Exclusive-mode output (~3 ms period)"))
                                .on_hover_text(tr(
                                    "绕过 Windows 混音引擎直接写声卡，输出延迟比共享模式少约 5ms。\n占用期间其他程序（游戏、Discord）不能在这个设备上出声，\n所以只建议给 LatRelay 单独用一个输出设备时开启。打不开时会自动改用共享模式。",
                                    "Writes straight to the device, bypassing the Windows mixer: about 5 ms less output latency than shared mode.\nWhile held, other apps (games, Discord) cannot play on this device,\nso only enable it when LatRelay has an output device to itself. Falls back to shared mode if it cannot open.",
                                ))
                                .changed()
                            {
                                self.dirty = true;
                            }
                        });
                    });
                    ui.end_row();
                }
            });
        });

        if self.receiver.is_some() {
            egui::CollapsingHeader::new(tr("详细统计", "Statistics")).id_salt("recv_detail").default_open(false).show(ui, |ui| {
                self.receiver_details(ui);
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
        ui.label(RichText::new(tr("延迟构成", "Latency breakdown")).strong());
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
        page_title(ui, tr("设置", "Settings"), "");
        card(ui, |ui| {
            card_title(ui, tr("常规", "General"), "");
            egui::Grid::new("set_g").num_columns(2).max_col_width(col2_width(ui)).spacing([14.0, 10.0]).show(ui, |ui| {
                ui.label(tr("设备名", "Device name"));
                if ui.add(egui::TextEdit::singleline(&mut self.cfg.device_name).desired_width(240.0)).on_hover_text(tr("在其他设备上显示的名字", "Name shown on other devices")).changed() {
                    self.dirty = true;
                }
                ui.end_row();
                ui.label("语言 / Language");
                ui.horizontal(|ui| {
                    use crate::i18n::Language;
                    let mut changed = false;
                    for (v, t) in [(Language::Auto, crate::i18n::tr("跟随系统", "System")), (Language::Zh, "中文"), (Language::En, "English")] {
                        changed |= ui.selectable_value(&mut self.cfg.language, v, t).changed();
                    }
                    if changed {
                        crate::i18n::set(self.cfg.language);
                        // 托盘菜单文字马上跟着换
                        self.last_tray_update = Instant::now() - Duration::from_secs(1);
                        self.dirty = true;
                    }
                });
                ui.end_row();
                ui.label(tr("外观", "Appearance"));
                ui.horizontal(|ui| {
                    let a = ui.selectable_value(&mut self.cfg.dark, true, tr("深色", "Dark")).changed();
                    let b = ui.selectable_value(&mut self.cfg.dark, false, tr("浅色", "Light")).changed();
                    if a || b {
                        apply_theme(ui.ctx(), self.cfg.dark);
                        self.dirty = true;
                    }
                });
                ui.end_row();
            });
        });

        card(ui, |ui| {
            card_title(ui, tr("启动与窗口", "Startup & window"), "");
            let mut li = self.login_item;
            if ui.checkbox(&mut li, tr("登录系统时自动启动（最小化）", "Launch at login (minimized)")).changed() {
                match crate::autostart::set_enabled(li) {
                    Ok(()) => self.login_item = crate::autostart::is_enabled(),
                    Err(e) => self.error = Some(format!("{e:#}")),
                }
            }
            if TRAY_SUPPORTED {
                let label = if cfg!(target_os = "macos") {
                    tr("在菜单栏显示图标", "Show icon in menu bar")
                } else {
                    tr("在任务栏通知区显示图标", "Show icon in notification area")
                };
                if ui
                    .checkbox(&mut self.cfg.tray, label)
                    .on_hover_text(tr("从图标菜单可以开始/停止发送、连接/断开、静音、退出，不用打开窗口", "Start/stop sending, connect/disconnect, mute or quit from the icon menu without opening the window"))
                    .changed()
                {
                    let (ctx, on) = (ui.ctx().clone(), self.cfg.tray);
                    self.set_tray(&ctx, on);
                    self.dirty = true;
                }
            }
            let bg = if self.cfg.tray && TRAY_SUPPORTED { tr("隐藏到图标", "Hide to icon") } else { tr("最小化", "Minimize") };
            let start_t = tf!("启动时{bg}", "{bg} on launch");
            let close_t = tf!(
                "关闭窗口时{bg}（继续在后台运行），用「退出」才真正退出",
                "{bg} when closing the window (keeps running); use Quit to exit"
            );
            for (v, t) in [
                (&mut self.cfg.auto_send, tr("启动后自动开始发送", "Start sending on launch")),
                (&mut self.cfg.auto_connect, tr("启动后自动连接上次的发送端", "Connect to last sender on launch")),
                (&mut self.cfg.start_minimized, start_t.as_str()),
                (&mut self.cfg.close_to_minimize, close_t.as_str()),
            ] {
                if ui.checkbox(v, t).changed() {
                    self.dirty = true;
                }
            }
        });

        #[cfg(target_os = "macos")]
        self.awdl_card(ui);

        card(ui, |ui| {
            card_title(ui, tr("关于与更新", "About & updates"), "");
            egui::Grid::new("about_g").num_columns(2).max_col_width(col2_width(ui)).spacing([14.0, 8.0]).show(ui, |ui| {
                ui.label(tr("版本", "Version"));
                ui.label(tf!("{}（协议 v{}）", "{} (protocol v{})", env!("CARGO_PKG_VERSION"), protocol::VERSION));
                ui.end_row();
                ui.label(tr("更新源", "Update source"));
                let hint = match crate::update::default_source() {
                    "" => tr("github:用户名/仓库名 或 https://…/latest.json", "github:user/repo or https://…/latest.json").to_string(),
                    d => d.to_string(),
                };
                if ui
                    .add(egui::TextEdit::singleline(&mut self.cfg.update_source).hint_text(hint).desired_width(320.0))
                    .on_hover_text(tr(
                        "GitHub 发布页写 github:用户名/仓库名；也可以填一个返回 {\"version\",\"url\",\"notes\"} 的地址",
                        "For GitHub releases use github:user/repo, or a URL that returns {\"version\",\"url\",\"notes\"}",
                    ))
                    .changed()
                {
                    self.dirty = true;
                }
                ui.end_row();
                ui.label("");
                if ui.checkbox(&mut self.cfg.update_auto, tr("启动时自动检查", "Check on launch")).changed() {
                    self.dirty = true;
                }
                ui.end_row();
                ui.label(tr("配置文件", "Config file"));
                ui.label(RichText::new(config::path().map(|p| p.display().to_string()).unwrap_or_default()).small());
                ui.end_row();
            });
            ui.add_space(4.0);
            let state = self.update.lock().unwrap().clone();
            let has_source = !self.update_source().is_empty();
            ui.horizontal(|ui| {
                let busy = state == UpdateState::Checking;
                if ui.add_enabled(has_source && !busy, egui::Button::new(tr("检查更新", "Check for updates"))).clicked() {
                    let ctx = ui.ctx().clone();
                    self.check_update(&ctx);
                }
                match &state {
                    UpdateState::Idle if !has_source => {
                        ui.label(RichText::new(tr("先填写更新源", "Enter an update source first")).weak());
                    }
                    UpdateState::Idle => {}
                    UpdateState::Checking => {
                        ui.spinner();
                        ui.label(tr("正在检查…", "Checking…"));
                    }
                    UpdateState::Done(Ok(crate::update::Outcome::UpToDate { latest })) => {
                        ui.colored_label(GREEN, tf!("已是最新（最新版本 {latest}）", "Up to date (latest {latest})"));
                    }
                    UpdateState::Done(Ok(crate::update::Outcome::Available { version, url, .. })) => {
                        ui.colored_label(BLUE, RichText::new(tf!("发现新版本 {version}", "New version {version} available")).strong());
                        if !url.is_empty() && ui.button(tr("打开下载页", "Open download page")).clicked() {
                            if let Err(e) = crate::update::open_url(url) {
                                self.error = Some(format!("{e:#}"));
                            }
                        }
                    }
                    UpdateState::Done(Err(e)) => {
                        ui.colored_label(RED, e);
                    }
                }
            });
            if let UpdateState::Done(Ok(crate::update::Outcome::Available { notes, .. })) = &state
                && !notes.trim().is_empty()
            {
                ui.label(RichText::new(notes.trim()).weak().small());
            }
            if let Some((name, ver)) = self.newer_peer() {
                banner(ui, Level::Info, &tf!(
                        "局域网里的「{name}」运行的是 {ver}，比本机的 {} 新",
                        "\"{name}\" on the LAN runs {ver}, newer than this device's {}",
                        crate::update::CURRENT
                    ));
            }
        });

        egui::CollapsingHeader::new(tr("低延迟小贴士", "Low-latency tips")).id_salt("tips").default_open(false).show(ui, |ui| {
            for t in [
                tr("尽量用有线网络；Wi-Fi 选 5GHz/6GHz，并关闭网卡节能。", "Use a wired network if you can; on Wi-Fi use 5/6 GHz and turn off adapter power saving."),
                tr("macOS 用 Wi-Fi 时，隔空投送/接力（AWDL）会造成周期性卡顿，传输时可暂时关闭。", "On macOS Wi-Fi, AirDrop/Handoff (AWDL) causes periodic stutter; turn them off while streaming."),
                tr("两端采样率一致（都设为 48kHz）可以省去重采样。", "Matching sample rates on both ends (both 48 kHz) avoids resampling."),
                tr("Windows 保持「最小音频引擎周期」开启，可把系统音频周期从 10ms 降到约 2.7ms。", "On Windows keep \"Minimum audio engine period\" on to cut the system audio period from 10 ms to about 2.7 ms."),
                tr("AI 降噪会增加 10ms 延迟；对延迟敏感时用噪声门。", "AI noise suppression adds 10 ms; use the noise gate when latency matters."),
                tr("不需要界面时可用命令行版本（latrelay send / latrelay recv），开销更低。", "If you don't need the GUI, the command line (latrelay send / latrelay recv) has lower overhead."),
            ] {
                ui.label(format!("·  {t}"));
            }
        });
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(14.0);
        ui.label(RichText::new("LatRelay").size(22.0).strong());
        ui.label(RichText::new(tr("低延迟音频中继", "Low-latency audio relay")).weak().small());
        ui.add_space(18.0);
        let items = [
            (tr("发送", "Send"), tr("把本机声音发出去", "Share your audio"), self.sender.is_some()),
            (tr("接收", "Receive"), tr("播放 / 当麦克风", "Play / use as mic"), self.receiver.is_some()),
            (tr("设置", "Settings"), tr("启动、外观", "Startup, appearance"), false),
        ];
        for (i, (t, sub, run)) in items.iter().enumerate() {
            if nav_item(ui, self.cfg.tab == i as u8, t, sub, *run) {
                self.cfg.tab = i as u8;
                self.dirty = true;
            }
            ui.add_space(2.0);
        }
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            ui.add_space(12.0);
            if ui.button(tr("退出", "Quit")).clicked() {
                self.quitting = true;
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
            ui.label(RichText::new(format!("v{}", env!("CARGO_PKG_VERSION"))).weak().small());
            let has_update = matches!(&*self.update.lock().unwrap(), UpdateState::Done(Ok(crate::update::Outcome::Available { .. })));
            if has_update && ui.link(RichText::new(tr("有新版本", "Update available")).color(BLUE).small()).clicked() {
                self.cfg.tab = 2;
            }
            ui.label(RichText::new(&self.cfg.device_name).small());
        });
    }
}

// ———————————————————————— 组件 ————————————————————————

/// 两列表格第二列的最大宽度：窗口窄时让说明文字换行，而不是把卡片撑出窗口。
fn col2_width(ui: &egui::Ui) -> f32 {
    (ui.available_width() - 150.0).max(220.0)
}

fn page_title(ui: &mut egui::Ui, title: &str, sub: &str) {
    ui.add_space(6.0);
    ui.label(RichText::new(title).size(22.0).strong());
    if !sub.is_empty() {
        ui.label(RichText::new(sub).weak());
    }
    ui.add_space(6.0);
}

fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let r = egui::Frame::new()
        .fill(ui.visuals().faint_bg_color)
        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::same(14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner;
    ui.add_space(8.0);
    r
}

fn card_title(ui: &mut egui::Ui, title: &str, note: &str) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(title).size(15.0).strong());
        if !note.is_empty() {
            ui.label(RichText::new(note).weak().small());
        }
    });
    ui.add_space(2.0);
}

fn status_chip(ui: &mut egui::Ui, color: Color32, text: &str) {
    ui.horizontal(|ui| {
        ui.colored_label(color, "●");
        ui.label(RichText::new(text).color(color).strong());
    });
}

fn primary_button(ui: &mut egui::Ui, text: &str, color: Color32) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(text).size(16.0).strong().color(Color32::WHITE))
            .fill(color)
            .min_size(egui::vec2(150.0, 42.0)),
    )
}

fn banner(ui: &mut egui::Ui, lv: Level, text: &str) {
    let c = match lv {
        Level::Info => BLUE,
        Level::Warn => AMBER,
        Level::Error => RED,
    };
    egui::Frame::new()
        .fill(c.gamma_multiply(0.15))
        .stroke(egui::Stroke::new(1.0, c.gamma_multiply(0.6)))
        .corner_radius(egui::CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(text).color(ui.visuals().strong_text_color()));
        });
}

fn nav_item(ui: &mut egui::Ui, selected: bool, title: &str, sub: &str, running: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 48.0), egui::Sense::click());
    let vis = ui.visuals().clone();
    let p = ui.painter();
    if selected {
        p.rect_filled(rect, 8.0, vis.selection.bg_fill.gamma_multiply(0.6));
    } else if resp.hovered() {
        p.rect_filled(rect, 8.0, vis.widgets.hovered.weak_bg_fill);
    }
    let x = rect.left() + 14.0;
    p.text(
        egui::pos2(x, rect.center().y - 9.0),
        egui::Align2::LEFT_CENTER,
        title,
        egui::FontId::proportional(15.5),
        vis.strong_text_color(),
    );
    p.text(
        egui::pos2(x, rect.center().y + 11.0),
        egui::Align2::LEFT_CENTER,
        if running { tr("运行中", "Running") } else { sub },
        egui::FontId::proportional(11.5),
        if running { GREEN } else { vis.weak_text_color() },
    );
    if running {
        p.circle_filled(egui::pos2(rect.right() - 16.0, rect.center().y), 4.5, GREEN);
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

fn preset_combo(ui: &mut egui::Ui, id: &str, v: &mut LatencyPreset) -> bool {
    let mut changed = false;
    egui::ComboBox::from_id_salt(id).width(200.0).selected_text(v.label()).show_ui(ui, |ui| {
        for p in LatencyPreset::ALL {
            changed |= ui.selectable_value(v, p, p.label()).changed();
        }
    });
    changed
}

fn kv(ui: &mut egui::Ui, k: &str, v: String) {
    ui.label(RichText::new(k).weak());
    ui.label(v);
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
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 16.0), egui::Sense::hover());
    let p = ui.painter();
    let mut x = rect.left();
    for (_, v, c) in parts {
        let w = (v / total) as f32 * rect.width();
        if w > 0.5 {
            p.rect_filled(egui::Rect::from_min_size(egui::pos2(x, rect.top()), egui::vec2(w, rect.height())), 3.0, c);
        }
        x += w;
    }
    ui.horizontal_wrapped(|ui| {
        for (n, v, c) in parts {
            ui.colored_label(c, "■");
            ui.label(format!("{n} {v:.2} ms"));
            ui.add_space(6.0);
        }
        ui.label(RichText::new(tf!("合计 {:.1} ms", "Total {:.1} ms", lat.total())).strong());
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
    egui::ComboBox::from_id_salt(id).selected_text(label(*v)).show_ui(ui, |ui| {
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
    ui.horizontal(|ui| {
        ui.label(RichText::new(if peak < 1e-5 { tr("电平  静音", "Level  silent").to_string() } else { tf!("电平 {db:>4.0} dB", "Level {db:>4.0} dB") }).weak().small());
        ui.add(egui::ProgressBar::new(frac).desired_height(8.0).fill(if db > -3.0 { AMBER } else { GREEN }));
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
                        Err(StartError::Cancelled) => a.note = None,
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
        card(ui, |ui| {
            card_title(ui, tr("网络", "Network"), "");
            let a = &mut self.awdl;
            let busy = a.pending.is_some();
            let mut on = a.guard.is_some() || busy;
            let r = ui
                .add_enabled(!busy, egui::Checkbox::new(&mut on, tr("LatRelay 运行期间关闭 AWDL（减少 Wi-Fi 周期性卡顿）", "Turn off AWDL while LatRelay runs (fewer periodic Wi-Fi stalls)")))
                .on_hover_text(tr(
                    "AWDL 是隔空投送、接力、随航等用的点对点 Wi-Fi，它会周期性切换信道，造成每 0.5 秒左右一次、最长约 70 ms 的卡顿。\n关闭期间隔空投送、无线随航、点对点隔空播放可能用不了，接力 / 通用剪贴板 / 通用控制可能不稳定；普通上网、局域网、蓝牙不受影响。\n需要输入一次管理员密码。LatRelay 退出（包括崩溃）后会自动恢复。",
                    "AWDL is the peer-to-peer Wi-Fi used by AirDrop, Handoff, Sidecar and more. It hops channels periodically, causing stalls of up to ~70 ms about every 0.5 s.\nWhile it is off, AirDrop, wireless Sidecar and peer-to-peer AirPlay may not work, and Handoff / Universal Clipboard / Universal Control may be unreliable. Normal Wi-Fi, LAN and Bluetooth are unaffected.\nAsks for an administrator password once. Restored automatically when LatRelay quits (even if it crashes).",
                ));
            if r.changed() {
                if on {
                    let (tx, rx) = std::sync::mpsc::channel();
                    let ctx = ui.ctx().clone();
                    std::thread::spawn(move || {
                        let _ = tx.send(crate::awdl::Guard::start());
                        ctx.request_repaint();
                    });
                    a.pending = Some(rx);
                    a.note = None;
                } else {
                    a.guard = None;
                    a.polled = None;
                    a.restoring = Some(Instant::now());
                }
            }
            let status = if busy {
                tr("等待输入管理员密码…", "Waiting for the administrator password…").to_string()
            } else {
                let restoring = a.restoring.is_some_and(|t| t.elapsed() < Duration::from_secs(3));
                match (a.guard.is_some(), up) {
                    (false, false) if restoring => tr("正在恢复 AWDL…", "Restoring AWDL…").into(),
                    (true, false) => tr("AWDL 已关闭；退出 LatRelay 后自动恢复。", "AWDL is off; it comes back when LatRelay quits.").into(),
                    (true, true) => tr("正在关闭 AWDL…", "Turning AWDL off…").into(),
                    (false, true) => tr("AWDL 现在开着。", "AWDL is currently on.").into(),
                    (false, false) => tr("AWDL 现在是关着的（不是 LatRelay 关的）。", "AWDL is currently off (not by LatRelay).").into(),
                }
            };
            ui.label(RichText::new(status).weak().small());
            if let Some((lv, msg)) = a.note.clone() {
                banner(ui, lv, &msg);
            }
        });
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

        egui::Panel::left("nav")
            .exact_size(176.0)
            .resizable(false)
            .frame(egui::Frame::new().fill(ui.visuals().window_fill).inner_margin(egui::Margin::symmetric(12, 0)))
            .show(ui, |ui| self.sidebar(ui));

        egui::CentralPanel::default().show(ui, |ui| {
            if let Some(e) = self.error.clone() {
                ui.horizontal(|ui| {
                    ui.add(egui::Label::new(RichText::new(&e).color(RED)).wrap());
                    if ui.small_button(tr("关闭", "Close")).clicked() {
                        self.error = None;
                    }
                });
            }
            egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
                // 不能直接 set_max_width(720)：它会把内容区撑得比窗口还宽
                let w = ui.available_width().min(720.0);
                ui.set_max_width(w);
                match self.cfg.tab {
                    0 => self.ui_sender(ui),
                    1 => self.ui_receiver(ui),
                    _ => self.ui_settings(ui),
                }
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
