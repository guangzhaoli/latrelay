//! 接收端的抖动缓冲 + 时钟漂移补偿重采样器。
//!
//! 这是决定延迟下限的核心模块：
//! - 网络线程把解码后的样本推进无锁 SPSC 环形缓冲（`rtrb`），音频回调从中取样；
//! - 回调里用一个 PI 控制器盯着缓冲水位，微调重采样比例（±0.5%），
//!   把水位稳定在"目标缓冲"附近，从而吸收两台机器声卡时钟的差异；
//! - 水位过高（例如网络突发后积压）时直接丢弃多余帧，延迟绝不累积；
//! - 欠载（缓冲空了）时输出静音并按策略抬高目标，稳定后再慢慢回落。
//!
//! 回调路径内：无锁、无分配、无系统调用。

use crate::resample::{History, SincTable, TAPS};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

/// 网络线程和音频回调之间共享的控制/统计量（全部原子）。
pub struct JitterShared {
    /// 目标缓冲（源采样率下的帧数），回调读，UI/网络线程可写。
    pub target_frames: AtomicU32,
    pub min_target_frames: AtomicU32,
    pub max_target_frames: AtomicU32,
    pub mode_adaptive: AtomicU32,
    /// 线性增益（f32 的位）。
    pub gain_bits: AtomicU32,
    // —— 以下由回调写，UI 读 ——
    pub fill_frames: AtomicU32,
    pub underruns: AtomicU64,
    pub skipped_frames: AtomicU64,
    pub drift_ppm_bits: AtomicU32,
    pub peak_bits: AtomicU32,
    /// 输出设备延迟（回调时刻 → 实际播放时刻），微秒。
    pub output_latency_us: AtomicU32,
    /// 回调实际帧数与相邻两次回调的间隔（用于实测设备周期，例如验证 Windows 引擎周期是否缩短）。
    pub callback_frames: AtomicU32,
    pub callback_interval_us: AtomicU32,
    /// 网络线程最近一次收到音频包的时刻（protocol::now_us）。用于区分
    /// "网络抖动导致的欠载"和"发送端本来就没在发（静音/重建/刚连上）"。
    pub last_packet_us: AtomicU64,
    /// 每包时长（微秒），由网络线程写入。
    pub packet_us: AtomicU32,
    /// 因流中断（非抖动）而重新预缓冲的次数。
    pub stream_gaps: AtomicU64,
    /// 网络滞留：最近一次明显的"包被网络扣住"事件，`(到达时刻 << 16) | 滞留时长(0.1ms)`，
    /// 由网络线程写（见 `HoldMeter`），回调用来判断欠载是不是网络卡顿造成的。
    pub net_hold: AtomicU64,
    /// 统计显示用：上次读取以来的最大网络滞留（微秒）。
    pub max_hold_us: AtomicU32,
    /// 近 `STALL_WINDOW_US` 内超过 `STALL_EVENT_US` 的网络卡顿次数和其中最长的一次（微秒），由网络线程写。
    /// 用来识别 Wi-Fi 周期性卡顿（如 Mac 的 AWDL），据此一次性把缓冲加到刚好盖住它，并在界面上提示。
    pub stall_count: AtomicU32,
    pub stall_peak_us: AtomicU32,
}

impl JitterShared {
    pub fn new(target_frames: u32, adaptive: bool, gain: f32) -> Arc<Self> {
        Arc::new(Self {
            target_frames: AtomicU32::new(target_frames),
            min_target_frames: AtomicU32::new(target_frames),
            max_target_frames: AtomicU32::new(target_frames.max(1) * 8),
            mode_adaptive: AtomicU32::new(adaptive as u32),
            gain_bits: AtomicU32::new(gain.to_bits()),
            fill_frames: AtomicU32::new(0),
            underruns: AtomicU64::new(0),
            skipped_frames: AtomicU64::new(0),
            drift_ppm_bits: AtomicU32::new(0f32.to_bits()),
            peak_bits: AtomicU32::new(0f32.to_bits()),
            output_latency_us: AtomicU32::new(0),
            callback_frames: AtomicU32::new(0),
            callback_interval_us: AtomicU32::new(0),
            last_packet_us: AtomicU64::new(0),
            packet_us: AtomicU32::new(2000),
            stream_gaps: AtomicU64::new(0),
            net_hold: AtomicU64::new(0),
            max_hold_us: AtomicU32::new(0),
            stall_count: AtomicU32::new(0),
            stall_peak_us: AtomicU32::new(0),
        })
    }

    pub fn set_gain(&self, g: f32) {
        self.gain_bits.store(g.to_bits(), Ordering::Relaxed);
    }
    pub fn drift_ppm(&self) -> f32 {
        f32::from_bits(self.drift_ppm_bits.load(Ordering::Relaxed))
    }
    /// 读取并清零峰值电平（UI 每帧调用一次）。
    pub fn take_peak(&self) -> f32 {
        f32::from_bits(self.peak_bits.swap(0f32.to_bits(), Ordering::Relaxed))
    }
}

/// 网络滞留估计：包在网络里比"最快路径"多待了多久。
///
/// 发送端时间戳 `ts_us` 是采集时刻（发送端时钟），两端时钟不同，但相邻两包的间隔可以比较：
/// 到达间隔比采集间隔多出来的部分就是网络多扣住的时间。按排队论的 Lindley 递推累积
/// （`d = max(0, d + 到达间隔 − 采集间隔)`），Wi-Fi 卡住 50ms 后一批包集中到达时，
/// 第一个包的滞留约 50ms，后面的依次递减。
/// 发送端真的停了（静音、重建）时，采集时间戳同样跳过这段时间，滞留仍约为 0 —— 这正是区分两者的依据。
#[derive(Default)]
pub struct HoldMeter {
    prev: Option<(u64, u64)>,
    delay: u64,
    /// 当前这次滞留事件的最大值及到达时刻（网络线程本地）。
    best: (u64, u64),
    /// 当前事件的最大滞留（事件结束时若超过 `STALL_EVENT_US` 记为一次卡顿）。
    ev_max: u64,
    /// 近 `STALL_WINDOW_US` 内的卡顿：(结束时刻, 滞留)。
    stalls: std::collections::VecDeque<(u64, u64)>,
}

/// 超过它的网络滞留算一次"卡顿"（会被统计、用于提示和抗卡顿缓冲）。
pub const STALL_EVENT_US: u64 = 20_000;
/// 卡顿统计窗口。
pub const STALL_WINDOW_US: u64 = 30_000_000;
/// 窗口内至少这么多次卡顿才算"周期性"，才会据此加缓冲（偶发一次不值得长期多等）。
pub const STALL_PERIODIC_MIN: u32 = 3;

/// 小于它的滞留视为正常抖动，不上报。
pub const NET_HOLD_MIN_US: u64 = 3_000;
/// 超过它的"滞留"不可信（发送端重启、时钟跳变），丢弃。
const NET_HOLD_MAX_US: u64 = 2_000_000;

impl HoldMeter {
    /// 每收到一个音频包调用一次，返回该包的网络滞留（微秒）。
    pub fn on_packet(&mut self, arrival: u64, ts: u64) -> u64 {
        let Some((pa, pt)) = self.prev else {
            self.prev = Some((arrival, ts));
            return 0;
        };
        if ts < pt {
            if pt - ts > 1_000_000 {
                // 发送端重启（时间戳从头开始）：重新起算
                *self = Self { prev: Some((arrival, ts)), ..Self::default() };
            }
            // 否则是乱序的旧包：不更新基准
            return 0;
        }
        let arr_gap = arrival.saturating_sub(pa);
        let ts_gap = ts - pt;
        self.prev = Some((arrival, ts));
        // 两端时钟有快慢（通常 <100ppm），不加处理的话滞留会随时间无限累积。
        // 每包额外扣掉 500ppm 的"泄漏"：比任何实际时钟差都大，所以干净链路上始终回到 0；
        // 对几十毫秒的卡顿只低估千分之几。
        let leak = (ts_gap / 2000).max(1);
        let d = (self.delay + arr_gap).saturating_sub(ts_gap + leak);
        self.delay = if d > NET_HOLD_MAX_US { 0 } else { d };
        self.delay
    }

    /// 同 `on_packet`，并把明显的滞留事件发布到共享状态。
    pub fn record(&mut self, sh: &JitterShared, arrival: u64, ts: u64) {
        let d = self.on_packet(arrival, ts);
        let mx = sh.max_hold_us.load(Ordering::Relaxed);
        if d as u32 > mx {
            sh.max_hold_us.store(d.min(u32::MAX as u64) as u32, Ordering::Relaxed);
        }
        self.track_stall(sh, arrival, d);
        if d < NET_HOLD_MIN_US {
            self.best = (0, 0); // 这次事件结束，下一次卡顿重新取最大值
            return;
        }
        // 同一事件只保留最大的那个（通常是卡顿后第一个到达的包）
        let (bd, bat) = self.best;
        if d > bd || arrival.saturating_sub(bat) > 200_000 {
            self.best = (d, arrival);
            sh.net_hold.store(pack_hold(arrival, d), Ordering::Relaxed);
        }
    }
}

impl HoldMeter {
    /// 卡顿统计：一次滞留事件（滞留从 ≥3ms 回落到 3ms 以下）结束时，最大值超过 20ms 就记一次；
    /// 窗口外的旧记录丢掉，有变化时发布次数和最长值。
    fn track_stall(&mut self, sh: &JitterShared, arrival: u64, d: u64) {
        let mut changed = false;
        if d >= NET_HOLD_MIN_US {
            self.ev_max = self.ev_max.max(d);
        } else if self.ev_max > 0 {
            if self.ev_max >= STALL_EVENT_US {
                if self.stalls.len() >= 256 {
                    self.stalls.pop_front();
                }
                self.stalls.push_back((arrival, self.ev_max));
                changed = true;
            }
            self.ev_max = 0;
        }
        while let Some(&(t, _)) = self.stalls.front() {
            if arrival.saturating_sub(t) <= STALL_WINDOW_US {
                break;
            }
            self.stalls.pop_front();
            changed = true;
        }
        if changed {
            let peak = self.stalls.iter().map(|&(_, h)| h).max().unwrap_or(0);
            sh.stall_count.store(self.stalls.len() as u32, Ordering::Relaxed);
            sh.stall_peak_us.store(peak.min(u32::MAX as u64) as u32, Ordering::Relaxed);
        }
    }
}

impl JitterShared {
    /// 周期性卡顿需要的缓冲（源帧数）：近 30 秒卡顿够多时 = 最长卡顿 × 1.15 + 1ms；否则 0。
    pub fn stall_cover_frames(&self, src_rate: f64) -> u32 {
        if self.stall_count.load(Ordering::Relaxed) < STALL_PERIODIC_MIN {
            return 0;
        }
        let peak = self.stall_peak_us.load(Ordering::Relaxed) as f64;
        ((peak * 1.15 + 1000.0) * src_rate / 1e6) as u32
    }
}

fn pack_hold(arrival: u64, hold_us: u64) -> u64 {
    (arrival << 16) | (hold_us / 100).min(0xFFFF)
}

fn unpack_hold(v: u64) -> (u64, u64) {
    (v >> 16, (v & 0xFFFF) * 100)
}

/// 音频回调侧的播放器。`src_channels` 是网络流的声道数，`dst_channels` 是输出设备的声道数。
pub struct Playout {
    cons: rtrb::Consumer<f32>,
    shared: Arc<JitterShared>,
    src_ch: usize,
    dst_ch: usize,
    /// 名义重采样步长 = 源采样率 / 输出采样率。
    nominal_step: f64,
    /// 当前帧内的分数位置 [0,1)。
    frac: f64,
    /// 每个声道的插值历史（sinc 窗口）。
    hist: [History; 8],
    sinc: SincTable,
    /// 平滑后的增益（避免拖动音量时的"拉链声"）及每帧平滑系数。
    gain_cur: f32,
    gain_k: f32,
    /// 起播淡入剩余帧数、淡入/淡出总长（约 1ms）。
    fade_in_left: usize,
    fade_len: usize,
    /// 上一帧的输出（每个输出声道），欠载时从它淡出到 0，避免直流跳变造成"咔"声。
    last_out: [f32; 8],
    /// 是否处于预缓冲（欠载后需要攒够目标水位才开始出声）。
    priming: bool,
    integ: f64,
    /// 距上次起播 / 积压丢弃 / 欠载过了多少秒。只有平稳播放一段时间后才更新积分项。
    settled_secs: f64,
    /// 无"抖动欠载"持续了多少秒（用于目标缓冲回落）。
    stable_secs: f64,
    /// 余量（回调消耗后剩余帧数）的窗口最小值：当前窗口 / 上一个完整窗口（控制量）。
    win_min_cur: f64,
    win_elapsed: f64,
    /// 连续多久没有新数据到达（秒）。
    dry_s: f64,
    /// 当前窗口里出现过断流（网络卡顿）：这个窗口的最小值不反映时钟差，不用于控制。
    win_stalled: bool,
    headroom: f64,
    /// 两次回调之间到达的最大帧数（突发量），1 秒窗口：当前 / 上一个。
    arr_max_cur: usize,
    arr_max_prev: usize,
    arr_elapsed: f64,
    /// 上次回调结束时的水位，用于计算本次之前到达了多少帧。
    last_after: Option<usize>,
    src_rate: f64,
    dst_rate: f64,
    /// 待判定的欠载时刻：等下一个包来了才知道它是抖动还是流中断。
    pending_underrun_us: Option<u64>,
    tmp: [f32; 8],
}

/// 欠载后若在这个时间内包又到了，就认定是网络抖动（应加大缓冲）；
/// 超过它仍没有包，则认定是发送端停发（静音、重建、断开），不调整缓冲。
const JITTER_RESUME_WINDOW_US: u64 = 30_000;
/// 欠载后这么久都没有包，直接判定为发送端停发。
const PENDING_GIVEUP_US: u64 = 1_000_000;

/// 漂移控制环的时间常数（秒）。P 项在 TC 秒内消除水位误差；
/// I 项按临界阻尼取 ki = 1/(4·TC²·rate)，学到的就是两端声卡的时钟差。
const TC: f64 = 1.0;
/// 起播、丢弃积压、欠载之后，至少平稳播放这么久才让积分项学习时钟差。
/// 这些事件之后的水位误差来自网络卡顿和重新起播，不是时钟差：Wi-Fi 每 0.5s 卡一次时，
/// 欠载那一侧的大负误差被幅度门限挡掉、起播后的正误差却能积进去，积分项会单向累积到上限。
const SETTLE_S: f64 = 1.0;
/// 积分项只在水位误差小于这么多秒时学习（再大就是瞬态，不是时钟差）。
const INTEG_GATE_S: f64 = 0.005;
/// 余量最小值的统计窗口（秒）。取最小值而不是平均值：它就是"最危险时刻"的真实安全余量，
/// 不受包到达相位造成的锯齿影响，也与回调大小无关。
const HEADROOM_WINDOW: f64 = 0.2;
/// 合法突发量 = 回调间隔 + 这么多秒的数据。
const MAX_BURST_EXTRA_S: f64 = 0.012;

impl Playout {
    pub fn new(
        cons: rtrb::Consumer<f32>,
        shared: Arc<JitterShared>,
        src_rate: u32,
        dst_rate: u32,
        src_ch: usize,
        dst_ch: usize,
    ) -> Self {
        let nominal_step = src_rate as f64 / dst_rate as f64;
        let gain0 = f32::from_bits(shared.gain_bits.load(Ordering::Relaxed));
        Self {
            cons,
            shared,
            src_ch: src_ch.clamp(1, 8),
            dst_ch: dst_ch.max(1),
            nominal_step,
            frac: 0.0,
            hist: [History::default(); 8],
            sinc: SincTable::for_step(nominal_step),
            gain_cur: gain0,
            // 时间常数 5ms 的一阶平滑
            gain_k: 1.0 - (-1.0 / (0.005 * dst_rate as f64)).exp() as f32,
            fade_in_left: 0,
            fade_len: (dst_rate as usize / 1000).max(8),
            last_out: [0.0; 8],
            priming: true,
            integ: 0.0,
            settled_secs: 0.0,
            dry_s: 0.0,
            win_stalled: false,
            stable_secs: 0.0,
            win_min_cur: f64::MAX,
            win_elapsed: 0.0,
            headroom: 0.0,
            arr_max_cur: 0,
            arr_max_prev: 0,
            arr_elapsed: 0.0,
            last_after: None,
            src_rate: src_rate as f64,
            dst_rate: dst_rate as f64,
            pending_underrun_us: None,
            tmp: [0.0; 8],
        }
    }

    #[inline]
    fn avail_frames(&self) -> usize {
        self.cons.slots() / self.src_ch
    }

    /// 从环形缓冲取一帧推进插值历史。没有数据时返回 false。
    #[inline]
    fn advance(&mut self) -> bool {
        if self.cons.slots() < self.src_ch {
            return false;
        }
        let Ok(chunk) = self.cons.read_chunk(self.src_ch) else {
            return false;
        };
        let (a, b) = chunk.as_slices();
        for (i, s) in a.iter().chain(b.iter()).enumerate() {
            self.tmp[i] = *s;
        }
        chunk.commit_all();
        for c in 0..self.src_ch {
            self.hist[c].push(self.tmp[c]);
        }
        true
    }

    fn skip_frames(&mut self, n: usize) {
        let n = n * self.src_ch;
        if let Ok(chunk) = self.cons.read_chunk(n) {
            chunk.commit_all();
        }
    }

    /// 判定之前的欠载属于哪一类，必要时按自适应策略抬高目标缓冲。
    ///
    /// - 欠载后很快（窗口内）又来了包，或者恢复后到达的包被网络扣住了足以解释这段空白的时间
    ///   （Wi-Fi 卡住后一批包集中到达）→ 网络抖动造成的欠载，计入「欠载」；
    /// - 包恢复了但没有被扣住（发送端采集时间戳同样跳过了这段时间），或 1 秒内都没恢复
    ///   → 发送端停过（静音、重建、断开），只算「中断」。
    fn resolve_pending_underrun(&mut self, now_us: u64, target: f64) {
        let Some(t) = self.pending_underrun_us else { return };
        let sh = &*self.shared;
        // Acquire：与网络线程先写 net_hold、再以 Release 写 last_packet_us 配对
        let last = sh.last_packet_us.load(Ordering::Acquire);
        if last <= t {
            if now_us.saturating_sub(t) > PENDING_GIVEUP_US {
                self.pending_underrun_us = None;
                sh.stream_gaps.fetch_add(1, Ordering::Relaxed);
            }
            return;
        }
        self.pending_underrun_us = None;
        let window = JITTER_RESUME_WINDOW_US + (target / self.src_rate * 1e6) as u64;
        let quick = last - t <= window;
        let (hold_at, hold) = unpack_hold(sh.net_hold.load(Ordering::Relaxed));
        let held = hold_at > t && hold >= NET_HOLD_MIN_US && 2 * hold >= hold_at - t;
        if !(quick || held) {
            sh.stream_gaps.fetch_add(1, Ordering::Relaxed);
            return;
        }
        self.stable_secs = 0.0;
        sh.underruns.fetch_add(1, Ordering::Relaxed);
        if sh.mode_adaptive.load(Ordering::Relaxed) != 0 {
            let max = sh.max_target_frames.load(Ordering::Relaxed);
            // 空白时长：被扣住的时间（网络卡顿）或欠载到恢复的时间。
            // 目标上限都盖不住的长卡顿，抬高目标也照样断音，只会白白增加延迟，所以不抬。
            let gap_us = if held { hold.max(last - t) } else { last - t };
            let gap_frames = gap_us as f64 * self.src_rate / 1e6;
            if gap_frames <= max as f64 {
                // 周期性卡顿（如 Wi-Fi 每 0.5s 卡一次）：直接加到刚好盖住最长的那次（含这次），
                // 而不是每断一次加 25%、断好几次才够；已经盖住大部分时再按 25% 加会冲过头（实测冲到 108ms，需要的是 91ms）。
                // 偶发欠载（还没形成周期性卡顿）仍按 25% 递增。
                let cover = sh.stall_cover_frames(self.src_rate);
                let want = if cover > 0 && cover <= max {
                    let this = (gap_frames * 1.15 + self.src_rate / 1000.0) as u32;
                    cover.max(this).max(target as u32 + 24)
                } else {
                    target as u32 + (target as u32 / 4).max(24)
                };
                sh.target_frames.store(want.min(max), Ordering::Relaxed);
            }
        }
    }

    /// 填充一个输出缓冲（交错，`dst_ch` 声道），用真实时钟。单元测试用。
    #[cfg(test)]
    pub fn render(&mut self, out: &mut [f32]) {
        self.render_at(out, crate::protocol::now_us());
    }

    /// 同 `render`，但由调用方给出"现在"（单元测试用模拟时钟）。
    pub fn render_at(&mut self, out: &mut [f32], now_us: u64) {
        let sh = Arc::clone(&self.shared); // 仅一次无竞争的原子自增
        let target = sh.target_frames.load(Ordering::Relaxed).max(1) as f64;
        let gain = f32::from_bits(sh.gain_bits.load(Ordering::Relaxed));
        let out_frames = out.len() / self.dst_ch;
        let dt = out_frames as f64 / self.dst_rate;
        self.resolve_pending_underrun(now_us, target);
        let avail = self.avail_frames();
        sh.fill_frames.store(avail as u32, Ordering::Relaxed);
        // 本次回调需要消耗的源帧数（含插值历史的余量）
        // 插值历史保存在独立窗口里，不占环形缓冲；稳态每次回调只消耗 out×step 帧（+2 取整余量）。
        let need = (out_frames as f64 * self.nominal_step).ceil() as usize + 2;
        // 起播那一次还要先推进 TAPS-1 帧填满插值窗口。
        let need_prime = need + TAPS;

        // 0) 统计突发量：上次回调之后到达了多少帧。第一次回调从 0 算起：
        //    否则 Windows 那种 10ms 一批的突发要等起播后欠载一次才学得到。
        {
            let prev = self.last_after.unwrap_or(0);
            // 真实突发（如 Windows 10ms 周期一次交付）不会超过"回调间隔 + 12ms"。
            // 超过的只可能是积压：Wi-Fi 卡住几十毫秒后集中补到、设备打开期间在 socket 里排队、
            // 线程被挂起后集中到达。积压不计入突发量（连上限值也不计）——否则突发余量会被顶到上限，
            // Wi-Fi 每次卡顿后的起播都多留约 20ms，而长卡顿照样断音。
            // 局限：如果某个发送端的正常交付粒度本身就超过"回调间隔 + 12ms"，它的突发也会被忽略，
            // 只能靠欠载后自适应抬高目标来兜底（目前 macOS / Windows 发送端都不会这样）。
            let cap = ((dt + MAX_BURST_EXTRA_S) * self.src_rate) as usize;
            let inflow = avail.saturating_sub(prev);
            if inflow <= cap {
                self.arr_max_cur = self.arr_max_cur.max(inflow);
            }
            // 断流检测：超过"回调间隔 + 最大正常突发间隔"都没来数据，就是网络卡住了
            // （正常交付最稀疏的是 Windows 发送端 10ms 一批，远小于这个门限）。
            self.dry_s = if inflow == 0 { self.dry_s + dt } else { 0.0 };
            if self.dry_s > dt + MAX_BURST_EXTRA_S {
                self.win_stalled = true;
            }
        }
        self.arr_elapsed += dt;
        if self.arr_elapsed >= 1.0 {
            self.arr_elapsed = 0.0;
            self.arr_max_prev = self.arr_max_cur;
            self.arr_max_cur = 0;
        }
        let max_arrival = self.arr_max_cur.max(self.arr_max_prev) as f64;
        // 超出"一次回调消耗量"的那部分才是真正需要额外预留的突发：
        // 包均匀到达时，两次回调之间流入的量本来就约等于一次回调的消耗（已由 need 覆盖）。
        let burst = (max_arrival - need as f64).max(0.0);

        // 1) 积压保护（考虑突发）：余量的峰值正常应在 目标 + 最大突发 附近；
        //    超过 2×目标 + 最大突发 说明有积压，立即丢弃到 目标 + 最大突发，延迟绝不累积。
        let headroom_now = avail as f64 - need as f64;
        if !self.priming && headroom_now > 2.0 * target + max_arrival {
            let keep = need as f64 + target + max_arrival;
            let drop = (avail as f64 - keep) as usize;
            self.skip_frames(drop);
            sh.skipped_frames.fetch_add(drop as u64, Ordering::Relaxed);
            self.win_min_cur = f64::MAX;
            self.headroom = target;
            self.settled_secs = 0.0;
        }

        // 2) 预缓冲：攒到 需求 + 目标 + 突发余量 才开始播放。
        //    预缓冲通常在一次突发刚到时结束；到下一次突发之前，除了本次回调的需求，还要再消耗
        //    "突发量 − 一次回调消耗"，不把它算进去就会在第一个周期里欠载（Windows 10ms 一次性交付 480 帧的情形）。
        if self.priming {
            if (self.avail_frames() as f64) < target + need_prime as f64 + burst {
                out.fill(0.0);
                self.last_after = Some(self.avail_frames());
                return;
            }
            self.priming = false;
            // 预缓冲期间若积压了远超门槛的数据（例如输出设备打开耗时、包在 socket 里排队），
            // 直接丢到门槛，起播即是低延迟。
            let keep = (target + need_prime as f64 + burst) as usize;
            let avail_now = self.avail_frames();
            if avail_now > keep + need {
                let drop = avail_now - keep;
                self.skip_frames(drop);
                sh.skipped_frames.fetch_add(drop as u64, Ordering::Relaxed);
            }
            // 积分项（已学到的时钟漂移）跨欠载保留，不重新收敛。
            // 余量真实最小值要一个完整窗口才能测出来；先假设正好在目标上（误差从 0 开始），
            // 而不是用此刻的峰值，否则控制器会误判为余量过多而加速消耗。
            self.headroom = target;
            self.win_min_cur = f64::MAX;
            self.win_elapsed = 0.0;
            // 先推进 TAPS-1 帧填满插值窗口；插值点在窗口中部，群延迟 TAPS/2 帧（约 0.17ms）。
            self.frac = (TAPS - 1) as f64;
            self.fade_in_left = self.fade_len;
            self.settled_secs = 0.0;
        }

        // 3) PI 控制器：控制量 = 余量（消耗后剩余）在 200ms 窗口内的最小值。
        let h = self.avail_frames() as f64 - need as f64;
        self.win_min_cur = self.win_min_cur.min(h);
        self.win_elapsed += dt;
        if self.win_elapsed >= HEADROOM_WINDOW {
            // 有断流的窗口：最小值是卡顿造成的下探（之后补到的积压会把它填回来），不是时钟差。
            // 保留上一个窗口的值，P、I 都不对它反应；否则大缓冲扛卡顿时控制器会持续放慢播放，
            // 把水位越抬越高（每 0.5s 卡 70ms 时实测漂移被推到约 −1900ppm，水位多出约 15ms）。
            if !self.win_stalled {
                self.headroom = self.win_min_cur;
            }
            self.win_min_cur = f64::MAX;
            self.win_elapsed = 0.0;
            // 窗口结束时仍在断流中（卡顿跨窗口），下一个窗口同样作废
            self.win_stalled = self.dry_s > dt + MAX_BURST_EXTRA_S;
        }
        let err_frames = self.headroom - target;
        let kp = 1.0 / (TC * self.src_rate);
        let ki = 1.0 / (4.0 * TC * TC * self.src_rate);
        // 条件积分：刚起播 / 丢弃积压 / 欠载不久，或误差很大（目标阶跃、网络慢了一阵）时冻结积分，
        // 避免把瞬态当成时钟漂移学进去。已学到的值跨欠载保留。
        // 误差门限取 目标 与 5ms 中较小者：真实时钟差每秒只积累约 0.1ms 误差（100ppm），
        // 大缓冲（如 80ms）时若门限跟着放大，一次几十毫秒的下探就会把积分项推偏上千 ppm。
        self.settled_secs += dt;
        let gate = target.min(INTEG_GATE_S * self.src_rate).max(48.0);
        if self.settled_secs >= SETTLE_S && err_frames.abs() < gate {
            self.integ = (self.integ + ki * err_frames * dt).clamp(-0.002, 0.002);
        }
        let adj = (kp * err_frames + self.integ).clamp(-0.005, 0.005);
        let step = self.nominal_step * (1.0 + adj);
        // 积分项 ≈ 两端时钟的长期差异（ppm）
        sh.drift_ppm_bits
            .store(((self.integ * 1e6) as f32).to_bits(), Ordering::Relaxed);

        // 4) 插值输出 + 声道映射 + 增益。
        let mut peak = 0f32;
        let mut underrun = false;
        for f in 0..out_frames {
            while self.frac >= 1.0 {
                if !self.advance() {
                    underrun = true;
                    break;
                }
                self.frac -= 1.0;
            }
            if underrun {
                // 从上一帧的值线性淡出到 0（约 1ms），之后补静音
                let rest = &mut out[f * self.dst_ch..];
                for (i, fr) in rest.chunks_exact_mut(self.dst_ch).enumerate() {
                    let k = 1.0 - (i + 1) as f32 / self.fade_len as f32;
                    for (c, s) in fr.iter_mut().enumerate() {
                        *s = if k > 0.0 && c < 8 { self.last_out[c] * k } else { 0.0 };
                    }
                }
                self.last_out = [0.0; 8];
                break;
            }
            let t = self.frac as f32;
            let base = f * self.dst_ch;
            self.gain_cur += (gain - self.gain_cur) * self.gain_k;
            let mut g = self.gain_cur;
            if self.fade_in_left > 0 {
                g *= 1.0 - self.fade_in_left as f32 / self.fade_len as f32;
                self.fade_in_left -= 1;
            }
            for c in 0..self.src_ch.min(8) {
                let v = self.sinc.interp(self.hist[c].window(), t);
                // 电平表显示"收到的"电平（音量/静音之前），静音时也能看出有没有声音进来
                peak = peak.max(v.abs());
                self.tmp[c] = v * g;
            }
            map_channels(&self.tmp[..self.src_ch], &mut out[base..base + self.dst_ch]);
            for (c, s) in out[base..base + self.dst_ch].iter_mut().enumerate() {
                // 软限幅：音量增益开太大时避免硬削波爆音。
                if s.abs() > 0.95 {
                    *s = s.signum() * (0.95 + 0.05 * ((s.abs() - 0.95) / 0.05).tanh());
                }
                if c < 8 {
                    self.last_out[c] = *s;
                }
            }
            self.frac += step;
        }

        let prev_peak = f32::from_bits(sh.peak_bits.load(Ordering::Relaxed));
        if peak > prev_peak {
            sh.peak_bits.store(peak.to_bits(), Ordering::Relaxed);
        }

        self.last_after = Some(self.avail_frames());

        // 5) 自适应目标缓冲。
        let adaptive = sh.mode_adaptive.load(Ordering::Relaxed) != 0;
        if underrun {
            // 不清零 stable_secs：静音造成的流中断不应阻止目标回落；
            // 只有判定为抖动欠载时才清零（见 resolve_pending_underrun）。
            self.priming = true;
            self.settled_secs = 0.0;
            if self.pending_underrun_us.is_none() {
                self.pending_underrun_us = Some(now_us);
            }
        } else if adaptive {
            self.stable_secs += dt;
            // 连续 8 秒没有抖动欠载 → 目标降低 1/16，逐步逼近下限。
            if self.stable_secs > 8.0 {
                self.stable_secs = 0.0;
                let min = sh.min_target_frames.load(Ordering::Relaxed);
                let max = sh.max_target_frames.load(Ordering::Relaxed);
                // 周期性卡顿还在（近 30 秒内）且上限盖得住：不回落到盖不住它的水平，
                // 否则每回落一次就断一次。卡顿消失 30 秒后才恢复正常回落。
                let cover = sh.stall_cover_frames(self.src_rate);
                let floor = if cover <= max { min.max(cover) } else { min };
                let t = target as u32;
                let dec = (t / 16).max(8);
                sh.target_frames
                    .store(t.saturating_sub(dec).max(floor), Ordering::Relaxed);
            }
        }
    }
}

/// 声道映射：单声道→铺满，立体声→单声道取平均，其余按序号对应、多余补零。
#[inline]
pub fn map_channels(src: &[f32], dst: &mut [f32]) {
    match (src.len(), dst.len()) {
        (s, d) if s == d => dst.copy_from_slice(src),
        (1, _) => dst.fill(src[0]),
        (s, 1) => dst[0] = src.iter().sum::<f32>() / s as f32,
        (s, d) => {
            for i in 0..d {
                dst[i] = if i < s { src[i] } else { 0.0 };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(prod: &mut rtrb::Producer<f32>, frames: usize, ch: usize, phase: &mut f64, rate: f64) {
        for _ in 0..frames {
            let v = (*phase * std::f64::consts::TAU).sin() as f32 * 0.5;
            *phase = (*phase + 440.0 / rate) % 1.0;
            for _ in 0..ch {
                let _ = prod.push(v);
            }
        }
    }

    /// 发送端时钟比接收端快 300ppm，验证水位被稳住而不是持续增长/耗尽。
    #[test]
    fn drift_is_compensated() {
        let (mut prod, cons) = rtrb::RingBuffer::new(48000 * 2);
        let shared = JitterShared::new(144, false, 1.0);
        let mut p = Playout::new(cons, shared.clone(), 48000, 48000, 2, 2);
        let mut out = vec![0f32; 64 * 2];
        let mut phase = 0.0;
        let mut debt = 0.0f64;
        // 模拟 60 秒：每 1ms 一个网络包（48 帧 × 1.0003），每 64 帧一次回调
        let mut produced = 0.0f64;
        let mut consumed = 0usize;
        for _ in 0..(48000 * 60 / 64) {
            // 生产端按略快的时钟推进到与本次回调同一时刻
            produced += 64.0 * 1.0003;
            while debt + 48.0 <= produced {
                feed(&mut prod, 48, 2, &mut phase, 48000.0);
                debt += 48.0;
            }
            p.render(&mut out);
            consumed += 64;
        }
        let _ = consumed;
        let fill = shared.fill_frames.load(Ordering::Relaxed);
        assert!(fill > 60 && fill < 300, "水位应稳定在目标附近，实际 {fill}");
        assert_eq!(shared.underruns.load(Ordering::Relaxed), 0);
        let ppm = shared.drift_ppm();
        assert!(ppm > 100.0 && ppm < 600.0, "应检测到约 +300ppm，实际 {ppm}");
    }

    /// 突发积压必须被立即丢弃，延迟不能累积。
    #[test]
    fn backlog_is_dropped() {
        let (mut prod, cons) = rtrb::RingBuffer::new(48000 * 2);
        let shared = JitterShared::new(96, false, 1.0);
        let mut p = Playout::new(cons, shared.clone(), 48000, 48000, 2, 2);
        let mut out = vec![0f32; 64 * 2];
        let mut phase = 0.0;
        feed(&mut prod, 4800, 2, &mut phase, 48000.0); // 100ms 积压
        p.render(&mut out); // 预缓冲结束
        p.render(&mut out); // 积压保护触发
        let left = p.avail_frames();
        assert!(left < 96 * 2 + 68 + 128, "积压后剩余 {left} 帧");
        assert!(shared.skipped_frames.load(Ordering::Relaxed) > 4000);
    }

    /// 启动时 socket 里积压了 300ms：起播时必须直接丢到门槛附近。
    #[test]
    fn startup_backlog_is_trimmed_on_prime() {
        let (mut prod, cons) = rtrb::RingBuffer::new(48000);
        let shared = JitterShared::new(96, true, 1.0);
        let mut p = Playout::new(cons, shared.clone(), 48000, 48000, 1, 1);
        let mut out = vec![0f32; 64];
        let mut phase = 0.0;
        p.render(&mut out); // 空，预缓冲中
        feed(&mut prod, 14400, 1, &mut phase, 48000.0); // 300ms 一次性涌入
        p.render(&mut out);
        let left = p.avail_frames();
        // 起播时积压被丢到门槛 = 目标 96 + 需求 66 + 插值窗口 16（积压不算突发），再消耗一次回调
        assert!(left <= 96 + 66 + 16, "起播后剩余 {left} 帧");
    }

    /// 欠载 → 静音输出、计数、自适应模式下目标上调。
    #[test]
    fn underrun_raises_target_in_adaptive_mode() {
        let (mut prod, cons) = rtrb::RingBuffer::new(4096);
        let shared = JitterShared::new(48, true, 1.0);
        let mut p = Playout::new(cons, shared.clone(), 48000, 48000, 1, 2);
        let mut out = vec![1f32; 64 * 2];
        let mut phase = 0.0;
        let t = 10_000_000u64;
        // 先正常送几次（每次回调前到 64 帧），让播放起来
        for _ in 0..4 {
            feed(&mut prod, 64, 1, &mut phase, 48000.0);
            p.render_at(&mut out, t - 5000);
        }
        assert!(!p.priming, "应已起播");
        // 包刚刚到过（1ms 前）→ 这是抖动欠载
        shared.last_packet_us.store(t - 1000, Ordering::Relaxed);
        // 不再送包，播放直到数据耗尽 → 欠载（待判定）
        for _ in 0..10 {
            p.render_at(&mut out, t);
            if p.pending_underrun_us.is_some() {
                break;
            }
        }
        assert!(p.pending_underrun_us.is_some());
        // 5ms 后包又来了 → 判定为抖动欠载
        shared.last_packet_us.store(t + 5000, Ordering::Relaxed);
        p.render_at(&mut out, t + 6000);
        assert!(shared.underruns.load(Ordering::Relaxed) >= 1);
        assert!(shared.target_frames.load(Ordering::Relaxed) > 48);
        assert!(out.iter().rev().take(10).all(|s| *s == 0.0));
    }

    #[test]
    fn hold_meter_cases() {
        // 平稳：每 2ms 一包
        let mut m = HoldMeter::default();
        for i in 0..50u64 {
            assert_eq!(m.on_packet(1_000_000 + i * 2000 + (i % 3) * 100, 7_000_000 + i * 2000) < 400, true);
        }
        // 网络卡住 50ms：之后 25 个包（发送端照常每 2ms 采集）同时到达
        let base_a = 1_000_000 + 49 * 2000;
        let base_t = 7_000_000 + 49 * 2000;
        let mut holds = Vec::new();
        for k in 1..=25u64 {
            holds.push(m.on_packet(base_a + 50_000 + k * 10, base_t + k * 2000));
        }
        assert!((47_000..=49_000).contains(&holds[0]), "首包滞留 {}", holds[0]);
        assert!(holds.windows(2).all(|w| w[1] < w[0]), "随后依次递减");

        // 发送端停 2 秒：采集时间戳同样跳过 → 不算滞留
        let mut m = HoldMeter::default();
        m.on_packet(1_000, 500);
        m.on_packet(3_000, 2_500);
        assert_eq!(m.on_packet(2_003_000, 2_002_500), 0);

        // 发送端重启：时间戳从头开始 → 重新起算，之后不产生假滞留
        let mut m = HoldMeter::default();
        m.on_packet(5_000_000, 9_000_000);
        assert_eq!(m.on_packet(5_002_000, 1_000), 0);
        assert_eq!(m.on_packet(5_004_000, 3_000), 0);

        // 时钟差：接收端时钟比发送端快 100ppm，干净链路跑 10 分钟也不能累积出假滞留；之后的真卡顿照样测得出
        let mut m = HoldMeter::default();
        let mut mx = 0;
        for i in 0..300_000u64 {
            mx = mx.max(m.on_packet(i * 20_002 / 10, 9_000_000 + i * 2000));
        }
        assert!(mx < 1000, "时钟差累积出 {mx}µs 假滞留");
        let (a, t) = (300_000u64 * 20_002 / 10, 9_000_000 + 300_000u64 * 2000);
        let h = m.on_packet(a + 50_000, t + 2000);
        assert!((47_000..=49_000).contains(&h), "{h}");

        // 乱序的旧包：忽略，且不影响下一个包
        let mut m = HoldMeter::default();
        m.on_packet(1_000, 10_000);
        m.on_packet(3_000, 12_000);
        assert_eq!(m.on_packet(3_100, 10_500), 0);
        assert_eq!(m.on_packet(5_000, 14_000), 0);
    }

    /// Windows 接收端 480 帧回调，Wi-Fi 卡住 50ms 后一批包集中到达：
    /// 应计为欠载（界面上的「断音」）而不是「发送端停过」；目标上限 16ms 盖不住 50ms，不抬目标。
    #[test]
    fn wifi_stall_counts_as_underrun_not_gap() {
        let (mut prod, cons) = rtrb::RingBuffer::new(48000);
        let shared = JitterShared::new(96, true, 1.0);
        let mut p = Playout::new(cons, shared.clone(), 48000, 48000, 1, 1);
        let mut out = vec![0f32; 480];
        let mut meter = HoldMeter::default();
        let mut phase = 0.0;
        let ts0 = 50_000_000u64; // 发送端时钟与接收端不同
        let (stall_from, stall_to) = (2_000_000u64, 2_050_000u64);
        let mut next_send = 0u64;
        let mut t = 700u64;
        let mut before = None;
        while t < 4_000_000 {
            while next_send <= t {
                let arrival = if (stall_from..stall_to).contains(&next_send) { stall_to } else { next_send };
                if arrival > t {
                    break;
                }
                feed(&mut prod, 96, 1, &mut phase, 48000.0);
                meter.record(&shared, arrival + 1, ts0 + next_send);
                shared.last_packet_us.store(arrival + 1, Ordering::Release);
                next_send += 2000;
            }
            if before.is_none() && t >= stall_from {
                before = Some((shared.underruns.load(Ordering::Relaxed), shared.stream_gaps.load(Ordering::Relaxed)));
            }
            p.render_at(&mut out, t);
            t += 10_000;
        }
        let (u0, g0) = before.unwrap();
        let du = shared.underruns.load(Ordering::Relaxed) - u0;
        let dg = shared.stream_gaps.load(Ordering::Relaxed) - g0;
        assert!(du >= 1, "卡顿应计为欠载（欠载 +{du}，中断 +{dg}）");
        assert_eq!(dg, 0, "卡顿不应算成发送端停过");
        assert_eq!(shared.target_frames.load(Ordering::Relaxed), 96, "上限盖不住的卡顿不抬目标");
    }

    /// Wi-Fi 每 0.5 秒卡 70ms、之后一批包集中补到（实测 Mac Wi-Fi 的情形）。
    /// 发送端每 `pkt_period_us` 一次性送来 `pkt_frames` 帧（同一批里的包采集时间戳按帧递增），
    /// 接收端每 `render_frames` 帧回调一次。返回 (出声时平均水位 ms, 欠载次数, 卡顿次数)。
    fn stall_sim(pkt_frames: usize, pkt_period_us: u64, render_frames: usize) -> (f64, u64, u64) {
        let (a, u, s, _) = stall_sim_for(pkt_frames, pkt_period_us, render_frames, 10_000_000.0, 96, true, 0.0);
        (a, u, s)
    }

    /// 同上，可指定时长，并返回最终的漂移估计（ppm）。两端时钟相同，所以漂移应接近 0。
    fn stall_sim_for(
        pkt_frames: usize,
        pkt_period_us: u64,
        render_frames: usize,
        end: f64,
        target: u32,
        adaptive: bool,
        skew_ppm: f64,
    ) -> (f64, u64, u64, f32) {
        let (a, u, n, ppm, _) = stall_sim_full(pkt_frames, pkt_period_us, render_frames, end, target, adaptive, skew_ppm, f64::MAX, 0.0);
        (a, u, n, ppm)
    }

    /// 完整版：卡顿只持续到 `stall_end`（µs），并且只统计 `count_from` 之后的欠载；返回共享状态供检查。
    #[allow(clippy::too_many_arguments)]
    fn stall_sim_full(
        pkt_frames: usize,
        pkt_period_us: u64,
        render_frames: usize,
        end: f64,
        target: u32,
        adaptive: bool,
        skew_ppm: f64,
        stall_end: f64,
        count_from: f64,
    ) -> (f64, u64, u64, f32, Arc<JitterShared>) {
        let (mut prod, cons) = rtrb::RingBuffer::new(48000);
        let shared = JitterShared::new(target, adaptive, 1.0);
        let mut p = Playout::new(cons, shared.clone(), 48000, 48000, 1, 1);
        let mut out = vec![0f32; render_frames];
        let mut meter = HoldMeter::default();
        let mut phase = 0.0;
        let mut next_send = 0u64;
        // 发送端时钟比接收端快 skew_ppm：包的实际间隔按比例缩短
        let mut next_send_f = 0f64;
        let send_period = pkt_period_us as f64 / (1.0 + skew_ppm * 1e-6);
        let render_us = render_frames as f64 * 1e6 / 48000.0;
        let mut t = 700.0f64;
        let (mut sum, mut n) = (0f64, 0f64);
        // 每 500ms 中的 [200ms, 270ms) 卡住
        let arrive = |s: u64| {
            let k = s % 500_000;
            if (s as f64) < stall_end && (200_000..270_000).contains(&k) { s - k + 270_000 } else { s }
        };
        let mut under_base = None;
        while t < end {
            while (next_send as f64) <= t {
                let a = arrive(next_send);
                if a as f64 > t {
                    break;
                }
                feed(&mut prod, pkt_frames, 1, &mut phase, 48000.0);
                meter.record(&shared, a + 1, 9_000_000 + next_send);
                shared.last_packet_us.store(a + 1, Ordering::Release);
                next_send_f += send_period;
                next_send = next_send_f as u64;
            }
            let u_before = shared.underruns.load(Ordering::Relaxed);
            p.render_at(&mut out, t as u64);
            if std::env::var("SDBG").is_ok() && shared.underruns.load(Ordering::Relaxed) != u_before {
                eprintln!("欠载 @ {:.1}ms（周期内 {:.1}ms） target={}", t / 1000.0, (t % 500_000.0) / 1000.0, shared.target_frames.load(Ordering::Relaxed));
            }
            if under_base.is_none() && t >= count_from {
                under_base = Some(shared.underruns.load(Ordering::Relaxed));
            }
            if t > 3_000_000.0 && !p.priming {
                sum += shared.fill_frames.load(Ordering::Relaxed) as f64;
                n += 1.0;
            }
            t += render_us;
        }
        let under = shared.underruns.load(Ordering::Relaxed) - under_base.unwrap_or(0);
        let stalls = (end.min(stall_end) / 500_000.0) as u64;
        (sum / n / 48.0, under, stalls, shared.drift_ppm(), shared)
    }

    /// Mac 发（2ms 一包）→ Windows 收（480 帧回调）。补到的积压不是"正常突发"，不能拿来抬高突发余量，
    /// 否则缓冲会一直停在 目标+回调+22ms（修正前实测与仿真都是约 34ms）。每次卡顿最多断一次。
    #[test]
    fn wifi_catchup_burst_does_not_inflate_buffer() {
        let (avg_ms, under, stalls) = stall_sim(96, 2000, 480);
        eprintln!("[wifi-catchup 480] 出声时平均水位 {avg_ms:.1}ms，欠载 {under}，卡顿 {stalls}");
        assert!(avg_ms < 17.0, "平均水位 {avg_ms:.1}ms（无卡顿时约 12ms）");
        assert!(under <= stalls, "起播门槛太低：每次卡顿断了不止一次（欠载 {under}，卡顿 {stalls}）");
    }

    /// 两端时钟完全相同、Wi-Fi 每 0.5s 卡 70ms：反复的欠载 / 重新起播不能被当成时钟漂移积分进去。
    /// （修正前积分项单向累积，1 分钟内顶到 +2000ppm 上限，播放持续偏快。）
    #[test]
    fn periodic_stalls_do_not_wind_up_drift() {
        for (pkt, period, render) in [(480, 10_000, 32), (96, 2000, 480), (96, 2000, 32)] {
            let (_, _, _, ppm) = stall_sim_for(pkt, period, render, 60_000_000.0, 96, true, 0.0);
            eprintln!("[stall-drift {pkt}/{render}] 漂移 {ppm:+.0}ppm");
            assert!(ppm.abs() < 100.0, "包 {pkt} 回调 {render}：漂移被卡顿带偏到 {ppm:+.0}ppm");
        }
    }

    /// 固定 80ms 缓冲扛住每 0.5s 一次的 70ms 卡顿（不欠载）：卡顿期间水位的下探不是时钟差，
    /// 不能让控制器放慢播放、把水位越抬越高。（修正前漂移被推到约 −1900ppm，水位多出约 15ms。）
    #[test]
    fn stall_dips_do_not_inflate_fixed_buffer() {
        for (pkt, period, render) in [(480, 10_000, 32), (96, 2000, 480), (96, 2000, 32)] {
            let (avg_ms, under, _, ppm) = stall_sim_for(pkt, period, render, 60_000_000.0, 3840, false, 0.0);
            eprintln!("[stall-fixed80 {pkt}/{render}] 平均水位 {avg_ms:.1}ms 欠载 {under} 漂移 {ppm:+.0}ppm");
            assert_eq!(under, 0);
            assert!(ppm.abs() < 100.0, "包 {pkt} 回调 {render}：漂移 {ppm:+.0}ppm");
            assert!(avg_ms < 90.0, "包 {pkt} 回调 {render}：平均水位 {avg_ms:.1}ms");
        }
    }

    /// 真实时钟差 ±300ppm 加上周期性卡顿：跳过卡顿窗口、收紧积分门限之后，仍要能学到时钟差，
    /// 水位不能持续漂走（2 分钟 ±300ppm 不补偿会累积 ±36ms），也不能多出欠载。
    #[test]
    fn real_drift_is_still_tracked_under_stalls() {
        for skew in [300.0, -300.0] {
            for (pkt, period, render) in [(480, 10_000, 32), (96, 2000, 480)] {
                let (avg_ms, under, _, ppm) = stall_sim_for(pkt, period, render, 120_000_000.0, 3840, false, skew);
                eprintln!("[skew {skew:+} fixed80 {pkt}/{render}] 平均水位 {avg_ms:.1}ms 欠载 {under} 漂移 {ppm:+.0}ppm");
                assert_eq!(under, 0);
                assert!((ppm as f64 - skew).abs() < 200.0, "应学到约 {skew:+}ppm，实际 {ppm:+.0}");
                assert!(avg_ms > 70.0 && avg_ms < 92.0, "平均水位 {avg_ms:.1}ms");
                let (avg_ms, under, stalls, _) = stall_sim_for(pkt, period, render, 120_000_000.0, 96, true, skew);
                eprintln!("[skew {skew:+} adaptive {pkt}/{render}] 平均水位 {avg_ms:.1}ms 欠载 {under}/{stalls}");
                assert!(under <= stalls + 2, "欠载 {under}，卡顿 {stalls}");
                assert!(avg_ms < 17.0, "平均水位 {avg_ms:.1}ms");
            }
        }
    }

    /// 「稳定」档（15ms 起、上限 120ms）遇到每 0.5s 一次的 70ms 卡顿：攒够 3 次卡顿后一次性加到
    /// 盖住它，之后不再断音（修正前每断一次只加 25%，并且每 8 秒回落一次又断）。
    #[test]
    fn stable_preset_covers_periodic_stalls() {
        for (pkt, period, render) in [(480, 10_000, 32), (96, 2000, 480)] {
            let (avg_ms, under_late, _, _, sh) =
                stall_sim_full(pkt, period, render, 60_000_000.0, 720, true, 0.0, f64::MAX, 5_000_000.0);
            let tgt_ms = sh.target_frames.load(Ordering::Relaxed) as f64 / 48.0;
            let all = sh.underruns.load(Ordering::Relaxed);
            eprintln!("[stable {pkt}/{render}] 欠载 共 {all}，5 秒后 {under_late}；目标 {tgt_ms:.1}ms 平均水位 {avg_ms:.1}ms");
            assert!(all <= 6, "前几秒最多断几次：{all}");
            assert_eq!(under_late, 0, "盖住之后不该再断");
            assert!((70.0..100.0).contains(&tgt_ms), "目标 {tgt_ms:.1}ms");
            assert_eq!(sh.stall_count.load(Ordering::Relaxed), 60);
        }
    }

    /// 卡顿只持续 20 秒：消失 30 秒后统计清零，缓冲恢复按原来的速度回落。
    /// 「低延迟」档（上限 16ms）盖不住 70ms 的卡顿，不会因为统计到卡顿就加缓冲。
    #[test]
    fn stall_floor_lifts_after_stalls_stop_and_low_preset_is_unaffected() {
        let (_, _, _, _, sh) = stall_sim_full(480, 10_000, 32, 100_000_000.0, 720, true, 0.0, 20_000_000.0, 0.0);
        assert_eq!(sh.stall_count.load(Ordering::Relaxed), 0);
        let tgt_ms = sh.target_frames.load(Ordering::Relaxed) as f64 / 48.0;
        eprintln!("[stall-stop] 卡顿停止 80 秒后目标 {tgt_ms:.1}ms");
        assert!(tgt_ms < 70.0, "卡顿消失后应开始回落：{tgt_ms:.1}ms");
        let (_, _, _, _, sh) = stall_sim_full(480, 10_000, 32, 30_000_000.0, 96, true, 0.0, f64::MAX, 0.0);
        let tgt_ms = sh.target_frames.load(Ordering::Relaxed) as f64 / 48.0;
        assert!(tgt_ms <= 16.0, "低延迟档不该超过上限：{tgt_ms:.1}ms");
    }

    /// Windows 发（每 10ms 一次性 480 帧）→ Mac 收（32 帧回调），同样的 Wi-Fi 卡顿。
    #[test]
    fn windows_bursts_with_wifi_stalls_on_small_renders() {
        let (avg_ms, under, stalls) = stall_sim(480, 10_000, 32);
        eprintln!("[wifi-catchup 32] 出声时平均水位 {avg_ms:.1}ms，欠载 {under}，卡顿 {stalls}");
        assert!(under <= stalls, "欠载 {under}，卡顿 {stalls}");
        assert!(avg_ms < 16.0, "平均水位 {avg_ms:.1}ms");
    }

    /// Windows 发 → Mac 默认 32 帧回调，无卡顿：收敛后不欠载。
    #[test]
    fn windows_bursts_with_32_frame_renders() {
        let (u, s, fill) = simulate(480, 10_000.0, 32, 96, 150.0, 300.0, 20.0);
        eprintln!("[burst 32] 平均水位 {:.0} 帧 = {:.2}ms", fill, fill / 48.0);
        assert_eq!(u, 0, "收敛后不应欠载");
        assert_eq!(s, 0, "突发不应被当成积压丢弃");
    }

    /// 发送端静音 2 秒（不发包）后恢复：只算流中断，目标缓冲不能被抬高。
    #[test]
    fn silence_gap_does_not_ratchet_target() {
        let (mut prod, cons) = rtrb::RingBuffer::new(48000);
        let shared = JitterShared::new(96, true, 1.0);
        let mut p = Playout::new(cons, shared.clone(), 48000, 48000, 1, 1);
        let mut out = vec![0f32; 64];
        let mut phase = 0.0;
        let mut now = 1_000_000u64;
        let cb_us = 64 * 1_000_000 / 48000;
        // 1 秒正常播放：每次回调前送 64 帧
        for _ in 0..750 {
            feed(&mut prod, 64, 1, &mut phase, 48000.0);
            shared.last_packet_us.store(now, Ordering::Relaxed);
            p.render_at(&mut out, now);
            now += cb_us;
        }
        let target_before = shared.target_frames.load(Ordering::Relaxed);
        // 2 秒没有任何包
        for _ in 0..1500 {
            p.render_at(&mut out, now);
            now += cb_us;
        }
        // 恢复
        for _ in 0..750 {
            feed(&mut prod, 64, 1, &mut phase, 48000.0);
            shared.last_packet_us.store(now, Ordering::Relaxed);
            p.render_at(&mut out, now);
            now += cb_us;
        }
        assert_eq!(shared.target_frames.load(Ordering::Relaxed), target_before);
        assert!(shared.stream_gaps.load(Ordering::Relaxed) >= 1);
        assert_eq!(shared.underruns.load(Ordering::Relaxed), 0);
        assert!(out.iter().any(|s| s.abs() > 0.1), "恢复后应重新出声");
    }


    /// 事件驱动模拟：发送端每 `pkt_period_us` 送来 `pkt_frames` 帧（带 ±jitter_us 抖动与时钟漂移），
    /// 接收端每 `render_frames` 帧回调一次。返回收敛后（前 3 秒之后）的 (抖动欠载, 丢弃帧数, 平均水位)。
    fn simulate(
        pkt_frames: usize,
        pkt_period_us: f64,
        render_frames: usize,
        target: u32,
        drift_ppm: f64,
        jitter_us: f64,
        seconds: f64,
    ) -> (u64, u64, f64) {
        let (mut prod, cons) = rtrb::RingBuffer::new(48000);
        let shared = JitterShared::new(target, false, 1.0);
        let mut p = Playout::new(cons, shared.clone(), 48000, 48000, 1, 1);
        let mut out = vec![0f32; render_frames];
        let mut phase = 0.0;
        let render_us = render_frames as f64 * 1e6 / 48000.0;
        let send_period = pkt_period_us / (1.0 + drift_ppm * 1e-6);
        let mut rng = 12345u64;
        let mut next_pkt = 0.0f64;
        let mut t_render = 700.0f64; // 与包到达错开相位
        let (mut u0, mut s0) = (0u64, 0u64);
        let (mut fill_sum, mut fill_n) = (0f64, 0f64);
        while t_render < seconds * 1e6 {
            while next_pkt <= t_render {
                rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let j = ((rng >> 33) as f64 / (1u64 << 31) as f64 - 0.5) * 2.0 * jitter_us;
                // 抖动只推迟到达，不改变顺序（简化）
                if next_pkt + j.max(0.0) <= t_render {
                    feed(&mut prod, pkt_frames, 1, &mut phase, 48000.0);
                    shared.last_packet_us.store(next_pkt as u64 + 1, Ordering::Relaxed);
                    next_pkt += send_period;
                } else {
                    break;
                }
            }
            p.render_at(&mut out, t_render as u64 + 1);
            if std::env::var("JDBG").is_ok() && t_render > 5e6 && t_render < 5.05e6 {
                eprintln!("t={:.1}ms fill_before={} headroom={:.0} integ={:.5} under={} prim={} arr={}/{}",
                    t_render/1000.0, shared.fill_frames.load(Ordering::Relaxed), p.headroom, p.integ,
                    shared.underruns.load(Ordering::Relaxed), p.priming, p.arr_max_cur, p.arr_max_prev);
            }
            t_render += render_us;
            if t_render >= 3e6 && u0 == 0 && s0 == 0 && fill_n == 0.0 {
                u0 = shared.underruns.load(Ordering::Relaxed) + 1; // +1 标记已记录
                s0 = shared.skipped_frames.load(Ordering::Relaxed) + 1;
            }
            if t_render >= 3e6 {
                fill_sum += shared.fill_frames.load(Ordering::Relaxed) as f64;
                fill_n += 1.0;
            }
        }
        (
            shared.underruns.load(Ordering::Relaxed) + 1 - u0,
            shared.skipped_frames.load(Ordering::Relaxed) + 1 - s0,
            fill_sum / fill_n,
        )
    }

    /// Windows 发送端未启用引擎优化：每 10ms 一次性到达 480 帧；Mac 接收端 128 帧回调；固定 2ms 目标。
    #[test]
    fn windows_bursts_with_small_renders() {
        let (u, s, fill) = simulate(480, 10_000.0, 128, 96, 150.0, 300.0, 20.0);
        eprintln!("[burst] 平均水位 {:.0} 帧 = {:.2}ms", fill, fill / 48.0);
        assert_eq!(u, 0, "收敛后不应欠载");
        assert_eq!(s, 0, "突发不应被当成积压丢弃");
        // 平均水位 ≈ 回调需求 + 目标 + 半个突发，即约 96+132+240
        assert!(fill < 700.0, "平均水位 {fill}");
    }

    /// 稳定 2ms 小包；Windows 接收端 10ms（480 帧）大回调；固定 2ms 目标。旧控制量下会持续欠载。
    #[test]
    fn steady_packets_with_large_renders() {
        let (u, s, fill) = simulate(96, 2_000.0, 480, 96, -150.0, 300.0, 20.0);
        eprintln!("[large-render] 平均水位 {:.0} 帧 = {:.2}ms", fill, fill / 48.0);
        assert_eq!(u, 0, "收敛后不应欠载");
        assert_eq!(s, 0, "不应丢弃");
        assert!(fill < 1200.0, "平均水位 {fill}");
    }

    #[test]
    fn resample_44k_to_48k_keeps_pitch_and_level() {
        let (mut prod, cons) = rtrb::RingBuffer::new(48000 * 4);
        let shared = JitterShared::new(256, false, 1.0);
        let mut p = Playout::new(cons, shared.clone(), 44100, 48000, 1, 1);
        let mut phase = 0.0;
        let mut out = vec![0f32; 128];
        let mut all = Vec::new();
        let (mut produced, mut fed) = (0.0f64, 0usize);
        for _ in 0..300 {
            produced += 128.0 * 44100.0 / 48000.0;
            while (fed as f64) + 64.0 <= produced + 300.0 {
                feed(&mut prod, 64, 1, &mut phase, 44100.0);
                fed += 64;
            }
            p.render(&mut out);
            all.extend_from_slice(&out);
        }
        let tail = &all[all.len() - 9600..];
        let crossings = tail.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
        // 200ms × 440Hz ≈ 88 个过零点
        assert!((84..=92).contains(&crossings), "过零点 {crossings}");
        let peak = tail.iter().fold(0f32, |m, s| m.max(s.abs()));
        assert!((peak - 0.5).abs() < 0.02, "峰值 {peak}");
    }

    /// 两端时钟差 ~200ppm 时插值相位持续转动：18kHz 正弦的电平在整个过程中必须保持恒定
    /// （旧的三次 Hermite 会在 0 与 -5dB 之间周期性起伏）。
    #[test]
    fn high_frequency_level_is_stable_under_drift() {
        let (src, dst) = (48000.0f64, 47990.0f64);
        let (mut prod, cons) = rtrb::RingBuffer::new(48000 * 4);
        let shared = JitterShared::new(256, false, 1.0);
        let mut p = Playout::new(cons, shared.clone(), src as u32, dst as u32, 1, 1);
        let mut ph = 0f64;
        let mut out = vec![0f32; 64];
        let mut all = Vec::new();
        let (mut produced, mut fed) = (0.0f64, 0usize);
        for _ in 0..(3 * 48000 / 64) {
            produced += 64.0 * src / dst;
            while (fed as f64) + 64.0 <= produced + 400.0 {
                for _ in 0..64 {
                    let _ = prod.push((ph * std::f64::consts::TAU).sin() as f32 * 0.5);
                    ph = (ph + 18000.0 / src) % 1.0;
                }
                fed += 64;
            }
            p.render(&mut out);
            all.extend_from_slice(&out);
        }
        // 跳过起播 0.5s，之后每 20ms 一个窗口算 RMS（18kHz 每周期只有约 2.7 个样本，样本峰值不可靠）
        let rms: Vec<f32> = all[24000..]
            .chunks_exact(960)
            .map(|w| (w.iter().map(|s| s * s).sum::<f32>() / w.len() as f32).sqrt())
            .collect();
        let (lo, hi) = rms.iter().fold((f32::MAX, 0f32), |(l, h), &x| (l.min(x), h.max(x)));
        let swing_db = 20.0 * (hi / lo).log10();
        let level_db = 20.0 * (lo / (0.5 / 2f32.sqrt())).log10();
        assert!(swing_db < 0.1, "18kHz 电平起伏 {swing_db:.2}dB");
        assert!(level_db > -0.5, "18kHz 衰减 {level_db:.2}dB");
    }

    #[test]
    fn channel_mapping() {
        let mut d = [0.0; 2];
        map_channels(&[0.3], &mut d);
        assert_eq!(d, [0.3, 0.3]);
        let mut m = [0.0; 1];
        map_channels(&[0.2, 0.4], &mut m);
        assert!((m[0] - 0.3).abs() < 1e-6);
        let mut six = [9.0; 6];
        map_channels(&[0.1, 0.2], &mut six);
        assert_eq!(six, [0.1, 0.2, 0.0, 0.0, 0.0, 0.0]);
    }
}
