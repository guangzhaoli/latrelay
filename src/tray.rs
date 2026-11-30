//! 托盘图标：macOS 菜单栏 / Windows 通知区。
//!
//! 菜单：状态（只读）· 显示主窗口 · 开始/停止发送 · 连接/断开 · 接收静音 · 退出。
//! Windows 上左键单击图标直接打开主窗口，右键出菜单；macOS 点击出菜单。
//!
//! 托盘事件在主线程的回调里到达，此时窗口可能是隐藏的（ui() 不运行）。所以回调只把命令
//! 放进通道并 `request_repaint()`，由 `App::logic()`（隐藏时也会被调用）取出处理。

use eframe::egui;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, OnceLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cmd {
    Show,
    ToggleSend,
    ToggleRecv,
    ToggleMute,
    Quit,
}

/// 托盘上要显示的状态。
#[derive(Clone, PartialEq, Default)]
pub struct View {
    pub status: String,
    pub tooltip: String,
    pub sending: bool,
    pub receiving: bool,
    pub can_connect: bool,
    pub recv_muted: bool,
    /// 菜单文字（随语言切换）。
    pub labels: Labels,
}

#[derive(Clone, PartialEq, Default)]
pub struct Labels {
    pub show: String,
    pub start_send: String,
    pub stop_send: String,
    pub connect: String,
    pub disconnect: String,
    pub mute: String,
    pub quit: String,
}

/// 图标 RGBA：几根高低不一的竖条（音量条）。
/// `template` = macOS 菜单栏模板图（纯黑 + 透明，系统按明暗主题着色）；否则为蓝底白条的彩色图标。
pub fn icon_rgba(size: u32, template: bool) -> Vec<u8> {
    const SS: u32 = 4; // 超采样抗锯齿
    let n = size * SS;
    let heights = [0.38f32, 0.72, 1.0, 0.62, 0.34];
    let pad = if template { 0.06 } else { 0.22 };
    let inner = n as f32 * (1.0 - 2.0 * pad);
    let slot = inner / heights.len() as f32;
    let bar_w = slot * 0.6;
    let mut out = vec![0u8; (size * size * 4) as usize];
    let corner = n as f32 * 0.22;
    for y in 0..size {
        for x in 0..size {
            let (mut cover_bar, mut cover_bg) = (0u32, 0u32);
            for sy in 0..SS {
                for sx in 0..SS {
                    let px = (x * SS + sx) as f32 + 0.5;
                    let py = (y * SS + sy) as f32 + 0.5;
                    // 圆角方形底
                    let (cx, cy) = (px.clamp(corner, n as f32 - corner), py.clamp(corner, n as f32 - corner));
                    if (px - cx).powi(2) + (py - cy).powi(2) <= corner * corner {
                        cover_bg += 1;
                    }
                    let rel = px - n as f32 * pad;
                    if rel < 0.0 || rel >= inner {
                        continue;
                    }
                    let i = (rel / slot) as usize;
                    let off = rel - i as f32 * slot;
                    let x0 = (slot - bar_w) / 2.0;
                    if off < x0 || off > x0 + bar_w {
                        continue;
                    }
                    let h = heights[i.min(heights.len() - 1)] * inner;
                    let top = n as f32 / 2.0 - h / 2.0;
                    // 竖条两端做成半圆
                    let r = bar_w / 2.0;
                    let cyb = py.clamp(top + r, top + h - r);
                    let cxb = n as f32 * pad + i as f32 * slot + x0 + r;
                    if (px - cxb).powi(2) + (py - cyb).powi(2) <= r * r {
                        cover_bar += 1;
                    }
                }
            }
            let a_bar = cover_bar as f32 / (SS * SS) as f32;
            let a_bg = cover_bg as f32 / (SS * SS) as f32;
            let o = ((y * size + x) * 4) as usize;
            if template {
                out[o + 3] = (a_bar * 255.0) as u8;
            } else {
                // 蓝底 (80,150,240) 上叠白条
                let (r, g, b) = (80.0 + (255.0 - 80.0) * a_bar, 150.0 + (255.0 - 150.0) * a_bar, 240.0 + 15.0 * a_bar);
                out[o] = r as u8;
                out[o + 1] = g as u8;
                out[o + 2] = b as u8;
                out[o + 3] = (a_bg * 255.0) as u8;
            }
        }
    }
    out
}

/// 窗口 / 任务栏图标。
pub fn window_icon() -> egui::IconData {
    egui::IconData { rgba: icon_rgba(64, false), width: 64, height: 64 }
}

struct Chan {
    tx: Sender<Cmd>,
    rx: Mutex<Receiver<Cmd>>,
    ctx: Mutex<Option<egui::Context>>,
}

fn chan() -> &'static Chan {
    static C: OnceLock<Chan> = OnceLock::new();
    C.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        Chan { tx, rx: Mutex::new(rx), ctx: Mutex::new(None) }
    })
}

fn push(cmd: Cmd) {
    let c = chan();
    let _ = c.tx.send(cmd);
    if let Some(ctx) = c.ctx.lock().unwrap().as_ref() {
        ctx.request_repaint();
    }
}

/// 取出所有待处理的托盘命令。
pub fn drain() -> Vec<Cmd> {
    chan().rx.lock().unwrap().try_iter().collect()
}

#[cfg(any(target_os = "macos", windows))]
mod imp {
    use super::*;
    use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

    pub struct Tray {
        icon: TrayIcon,
        status: MenuItem,
        show: MenuItem,
        send: MenuItem,
        recv: MenuItem,
        mute: CheckMenuItem,
        quit: MenuItem,
        view: View,
    }

    /// 菜单项 id → 命令（菜单事件回调是全局的，只能设一次，所以 id 也放全局）。
    fn ids() -> &'static Mutex<Vec<(MenuId, Cmd)>> {
        static IDS: OnceLock<Mutex<Vec<(MenuId, Cmd)>>> = OnceLock::new();
        IDS.get_or_init(|| Mutex::new(Vec::new()))
    }

    fn install_handlers() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            MenuEvent::set_event_handler(Some(std::sync::Arc::new(|e: MenuEvent| {
                let cmd = ids().lock().unwrap().iter().find(|(id, _)| *id == e.id).map(|(_, c)| *c);
                if let Some(c) = cmd {
                    push(c);
                }
            })));
            TrayIconEvent::set_event_handler(Some(|e: TrayIconEvent| {
                // Windows：左键单击图标 = 打开主窗口（右键才出菜单）
                if cfg!(windows)
                    && let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e
                {
                    push(Cmd::Show);
                }
            }));
        });
    }

    impl Tray {
        pub fn new(ctx: &egui::Context, view: &View) -> anyhow::Result<Tray> {
            *chan().ctx.lock().unwrap() = Some(ctx.clone());
            install_handlers();
            let l = &view.labels;
            let status = MenuItem::new(&view.status, false, None);
            let show = MenuItem::new(&l.show, true, None);
            let send = MenuItem::new(&l.start_send, true, None);
            let recv = MenuItem::new(&l.connect, view.can_connect, None);
            let mute = CheckMenuItem::new(&l.mute, true, view.recv_muted, None);
            let quit = MenuItem::new(&l.quit, true, None);
            let menu = Menu::new();
            menu.append_items(&[
                &status,
                &PredefinedMenuItem::separator(),
                &show,
                &PredefinedMenuItem::separator(),
                &send,
                &recv,
                &mute,
                &PredefinedMenuItem::separator(),
                &quit,
            ])?;
            *ids().lock().unwrap() = vec![
                (show.id().clone(), Cmd::Show),
                (send.id().clone(), Cmd::ToggleSend),
                (recv.id().clone(), Cmd::ToggleRecv),
                (mute.id().clone(), Cmd::ToggleMute),
                (quit.id().clone(), Cmd::Quit),
            ];
            let template = cfg!(target_os = "macos");
            let size = if template { 36 } else { 32 };
            let icon = Icon::from_rgba(icon_rgba(size, template), size, size)?;
            let b = TrayIconBuilder::new().with_menu(Box::new(menu)).with_tooltip(&view.tooltip);
            #[cfg(target_os = "macos")]
            let b = b.with_icon_templated(icon);
            #[cfg(not(target_os = "macos"))]
            let b = b.with_icon(icon);
            let icon = b
                .with_menu_on_left_click(!cfg!(windows))
                .build()?;
            let mut t = Tray { icon, status, show, send, recv, mute, quit, view: View::default() };
            t.update(view);
            Ok(t)
        }

        /// 只在内容变化时才调系统 API。
        pub fn update(&mut self, v: &View) {
            if *v == self.view {
                return;
            }
            let l = &v.labels;
            self.status.set_text(&v.status);
            self.show.set_text(&l.show);
            self.send.set_text(if v.sending { &l.stop_send } else { &l.start_send });
            self.recv.set_text(if v.receiving { &l.disconnect } else { &l.connect });
            self.recv.set_enabled(v.receiving || v.can_connect);
            self.mute.set_text(&l.mute);
            self.mute.set_checked(v.recv_muted);
            self.quit.set_text(&l.quit);
            let _ = self.icon.set_tooltip(Some(&v.tooltip));
            self.view = v.clone();
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod imp {
    use super::*;
    pub struct Tray;
    impl Tray {
        pub fn new(_ctx: &egui::Context, _view: &View) -> anyhow::Result<Tray> {
            anyhow::bail!("{}", crate::i18n::tr("当前系统不支持托盘图标", "Tray icon is not supported on this system"))
        }
        pub fn update(&mut self, _v: &View) {}
    }
}

pub use imp::Tray;

/// macOS：隐藏到托盘时把程序从 Dock 拿掉（否则点 Dock 图标也唤不回窗口）；显示时放回并激活。
pub fn set_dock_visible(visible: bool) {
    #[cfg(target_os = "macos")]
    {
        use objc2::MainThreadMarker;
        use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
        if let Some(mtm) = MainThreadMarker::new() {
            let app = NSApplication::sharedApplication(mtm);
            app.setActivationPolicy(if visible {
                NSApplicationActivationPolicy::Regular
            } else {
                NSApplicationActivationPolicy::Accessory
            });
            if visible {
                #[allow(deprecated)]
                app.activateIgnoringOtherApps(true);
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = visible;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_has_shape() {
        let t = icon_rgba(36, true);
        let opaque = t.chunks(4).filter(|p| p[3] > 128).count();
        // 五根竖条大约占 25%–45% 的面积
        assert!((36 * 36 / 5..36 * 36 / 2).contains(&opaque), "{opaque}");
        let c = icon_rgba(32, false);
        assert_eq!(c.len(), 32 * 32 * 4);
        assert!(c[3] < 64, "圆角外应透明");
        let mid = ((16 * 32 + 16) * 4) as usize;
        assert!(c[mid] > 200 && c[mid + 3] == 255, "中心应为白色竖条");
    }
}
