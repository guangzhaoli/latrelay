//! 线程调度相关的小工具。

use std::time::{Duration, Instant};

/// 把当前线程提到最高优先级（网络收包线程、测试音线程用）。失败则静默忽略。
pub fn boost_thread() {
    use thread_priority::{set_current_thread_priority, ThreadPriority};
    let _ = set_current_thread_priority(ThreadPriority::Max);
}

/// 高精度睡眠：先粗睡，最后一小段自旋。仅用于测试音源（真实采集由声卡时钟驱动）。
/// macOS 的 sleep 精度在 100µs 内，只需自旋最后 150µs；Windows 的 sleep 粒度约 1ms
/// （Rust 标准库使用高精度定时器），需要留 1.2ms 自旋。
#[cfg(windows)]
const SPIN: Duration = Duration::from_micros(1200);
#[cfg(not(windows))]
const SPIN: Duration = Duration::from_micros(150);

pub fn sleep_until(deadline: Instant) {
    loop {
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let left = deadline - now;
        if left > SPIN {
            std::thread::sleep(left - SPIN);
        } else {
            std::hint::spin_loop();
        }
    }
}

/// 设备缓冲自动保护：最近 10 秒内设备 xrun 超过 5 次，就把缓冲翻倍（上限 512 帧）。
/// 默认缓冲可以设得很激进（16/32 帧），机器负载高时自动退回安全值。
pub struct XrunGuard {
    mark_xruns: u64,
    mark_at: std::time::Instant,
}

impl XrunGuard {
    pub fn new(xruns: u64) -> Self {
        Self { mark_xruns: xruns, mark_at: std::time::Instant::now() }
    }
    /// 每次维护时调用；需要加大缓冲时返回新的帧数。`buffer == 0` 表示用设备默认值，不处理。
    pub fn check(&mut self, xruns: u64, buffer: u32) -> Option<u32> {
        if self.mark_at.elapsed() < std::time::Duration::from_secs(10) {
            return None;
        }
        let delta = xruns.saturating_sub(self.mark_xruns);
        self.mark_xruns = xruns;
        self.mark_at = std::time::Instant::now();
        if delta > 5 && buffer != 0 && buffer < 512 {
            Some((buffer * 2).min(512))
        } else {
            None
        }
    }
}
