//! 设置持久化：JSON 文件，位于系统配置目录。
//! macOS：~/Library/Application Support/LatRelay/config.json
//! Windows：%APPDATA%\LatRelay\config.json

use crate::i18n::tr;
use crate::receiver::ReceiverConfig;
use crate::sender::SenderConfig;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LatencyPreset {
    /// 1ms 起步、自适应：有线局域网首选
    Extreme,
    /// 2ms 起步、自适应（默认）
    Low,
    /// 5ms 起步、自适应：一般 Wi-Fi
    Balanced,
    /// 15ms 起步、自适应、上限 120ms：差的 Wi-Fi，或周期性卡顿的 Wi-Fi（会把缓冲加到刚好盖住卡顿）
    Stable,
    /// 用户手动指定、固定不变
    Custom,
}

impl LatencyPreset {
    pub fn label(self) -> &'static str {
        match self {
            LatencyPreset::Extreme => tr("极限（有线）", "Extreme (wired)"),
            LatencyPreset::Low => tr("低延迟", "Low latency"),
            LatencyPreset::Balanced => tr("均衡（Wi-Fi）", "Balanced (Wi-Fi)"),
            LatencyPreset::Stable => tr("稳定（抗 Wi-Fi 卡顿）", "Stable (Wi-Fi stalls)"),
            LatencyPreset::Custom => tr("自定义（固定）", "Custom (fixed)"),
        }
    }
    /// 档位对应的设备缓冲帧数（发送端采集 + 接收端输出）。None = 自定义，保持用户设置。
    /// 默认档位就用 32 帧：实测往返比 64 帧低约 1.4ms；xrun 过多时会自动加倍。
    pub fn buffer_frames(self) -> Option<u32> {
        match self {
            LatencyPreset::Extreme => Some(16),
            LatencyPreset::Low => Some(32),
            LatencyPreset::Balanced => Some(64),
            LatencyPreset::Stable => Some(128),
            LatencyPreset::Custom => None,
        }
    }
    /// 每包上限（毫秒）。发送端按回调即时发包，上限只在设备回调很大（如 Windows 10ms）时起作用。
    pub fn max_packet_ms(self) -> Option<f32> {
        match self {
            LatencyPreset::Extreme => Some(1.0),
            LatencyPreset::Low | LatencyPreset::Balanced => Some(2.0),
            LatencyPreset::Stable => Some(5.0),
            LatencyPreset::Custom => None,
        }
    }
    /// 档位说明（界面上显示）。
    pub fn hint(self) -> &'static str {
        match self {
            LatencyPreset::Extreme => tr(
                "有线网络、电脑负载不高时用。设备缓冲 16 帧，抖动缓冲从 1ms 起",
                "Wired network, lightly loaded PC. 16-frame device buffer, jitter buffer from 1 ms",
            ),
            LatencyPreset::Low => tr(
                "推荐。设备缓冲 32 帧，抖动缓冲从 2ms 起，断音时自动加大",
                "Recommended. 32-frame device buffer, jitter buffer from 2 ms, grows on dropouts",
            ),
            LatencyPreset::Balanced => tr(
                "一般 Wi-Fi。设备缓冲 64 帧，抖动缓冲从 5ms 起",
                "Typical Wi-Fi. 64-frame device buffer, jitter buffer from 5 ms",
            ),
            LatencyPreset::Stable => tr(
                "Wi-Fi 周期性卡顿、信号差或老电脑时用。设备缓冲 128 帧，抖动缓冲从 15ms 起，检测到周期性卡顿时直接加到刚好盖住它（最多 120ms），不再每次都断音",
                "Periodic Wi-Fi stalls, weak Wi-Fi or older PC. 128-frame device buffer, jitter buffer from 15 ms; on periodic stalls it jumps straight to just cover them (up to 120 ms) instead of dropping out every time",
            ),
            LatencyPreset::Custom => tr(
                "在「高级」里手动设置缓冲，抖动缓冲固定不自适应",
                "Set buffers manually under Advanced; jitter buffer is fixed, not adaptive",
            ),
        }
    }
    pub fn target_ms(self) -> Option<f32> {
        match self {
            LatencyPreset::Extreme => Some(1.0),
            LatencyPreset::Low => Some(2.0),
            LatencyPreset::Balanced => Some(5.0),
            LatencyPreset::Stable => Some(15.0),
            LatencyPreset::Custom => None,
        }
    }
    pub const ALL: [LatencyPreset; 5] = [
        LatencyPreset::Extreme,
        LatencyPreset::Low,
        LatencyPreset::Balanced,
        LatencyPreset::Stable,
        LatencyPreset::Custom,
    ];
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub device_name: String,
    pub sender: SenderConfig,
    pub receiver: ReceiverConfig,
    pub preset: LatencyPreset,
    /// 接收端"麦克风模式"：输出到虚拟声卡，供其他软件当麦克风用
    pub mic_mode: bool,
    pub tab: u8,
    pub dark: bool,
    /// 发送端的延迟档位（决定采集缓冲和每包上限）。
    pub sender_preset: LatencyPreset,
    pub recv_muted: bool,
    /// 启动时自动开始发送 / 自动连接上次的发送端。
    pub auto_send: bool,
    pub auto_connect: bool,
    /// 关闭窗口时最小化而不是退出；启动时最小化。
    pub close_to_minimize: bool,
    pub start_minimized: bool,
    /// 显示托盘图标（macOS 菜单栏 / Windows 通知区）。开着时"最小化"改为隐藏到托盘。
    pub tray: bool,
    /// 更新源：`github:用户名/仓库名` 或返回 JSON 的 https 地址；空 = 用编译时预置的。
    pub update_source: String,
    /// 启动时自动检查更新。
    pub update_auto: bool,
    /// 界面语言（默认英文）。
    pub language: crate::i18n::Language,
    /// macOS：LatRelay 运行期间关闭 AWDL（默认开；启动时 AWDL 开着就弹一次管理员密码框）。
    pub awdl_off: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            device_name: crate::net::default_device_name(),
            sender: SenderConfig::default(),
            receiver: ReceiverConfig::default(),
            preset: LatencyPreset::Low,
            mic_mode: false,
            tab: 0,
            dark: true,
            sender_preset: LatencyPreset::Low,
            recv_muted: false,
            auto_send: false,
            auto_connect: false,
            close_to_minimize: false,
            start_minimized: false,
            tray: true,
            update_source: String::new(),
            update_auto: false,
            language: crate::i18n::Language::En,
            awdl_off: true,
        }
    }
}

impl AppConfig {
    /// 把档位落实到具体参数（自定义档位不动用户的设置）。启动时和切换档位时调用。
    pub fn apply_presets(&mut self) {
        if let Some(t) = self.preset.target_ms() {
            self.receiver.target_ms = t;
            self.receiver.adaptive = true;
        } else {
            self.receiver.adaptive = false;
        }
        if let Some(b) = self.preset.buffer_frames() {
            self.receiver.buffer_frames = b;
        }
        if let Some(b) = self.sender_preset.buffer_frames() {
            self.sender.buffer_frames = b;
        }
        if let Some(ms) = self.sender_preset.max_packet_ms() {
            self.sender.packet_ms = ms;
        }
    }
}

pub fn path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("LatRelay").join("config.json"))
}

pub fn load() -> AppConfig {
    path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save(cfg: &AppConfig) {
    let Some(p) = path() else { return };
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(s) = serde_json::to_string_pretty(cfg) {
        // 先写临时文件再改名，避免中途崩溃写坏配置
        let tmp = p.with_extension("json.tmp");
        if std::fs::write(&tmp, s).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_config_gets_new_defaults() {
        // 旧版本存的配置里没有这些键：升级后用新默认值
        let c: AppConfig = serde_json::from_str(r#"{"tab": 1, "language": "Zh"}"#).unwrap();
        assert!(c.awdl_off);
        assert_eq!(c.language, crate::i18n::Language::Zh);
        assert_eq!(AppConfig::default().language, crate::i18n::Language::En);
    }
}
