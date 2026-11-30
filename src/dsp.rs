//! 发送端信号处理链：
//!
//! ```text
//! [10ms 块：回声消除 → RNNoise 降噪 → 自动增益]（任一开启时，固定 +10ms）→ 增益 → 噪声门（零延迟）
//! ```
//!
//! 回声消除 / 自动增益只对麦克风有意义，采集系统声音时不生效。
//! 块处理三项共用同一个 10ms 块，开几个都只多 10ms；全关时整段跳过、零延迟。
//! 全部在采集回调里就地处理，预分配缓冲，稳态无分配。

use crate::voice::Voice;
use nnnoiseless::DenoiseState;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

/// UI 可实时调节的参数。
pub struct DspParams {
    pub gain_bits: AtomicU32,
    pub gate_enabled: AtomicBool,
    /// 噪声门阈值（线性幅度）。
    pub gate_threshold_bits: AtomicU32,
    pub denoise_enabled: AtomicBool,
    pub aec_enabled: AtomicBool,
    pub agc_enabled: AtomicBool,
    pub muted: AtomicBool,
}

impl DspParams {
    pub fn new(gain_db: f32, gate: bool, gate_db: f32, denoise: bool) -> Arc<Self> {
        Arc::new(Self {
            gain_bits: AtomicU32::new(db_to_lin(gain_db).to_bits()),
            gate_enabled: AtomicBool::new(gate),
            gate_threshold_bits: AtomicU32::new(db_to_lin(gate_db).to_bits()),
            denoise_enabled: AtomicBool::new(denoise),
            aec_enabled: AtomicBool::new(false),
            agc_enabled: AtomicBool::new(false),
            muted: AtomicBool::new(false),
        })
    }
    pub fn set_gain_db(&self, db: f32) {
        self.gain_bits.store(db_to_lin(db).to_bits(), Ordering::Relaxed);
    }
    pub fn set_gate_db(&self, db: f32) {
        self.gate_threshold_bits.store(db_to_lin(db).to_bits(), Ordering::Relaxed);
    }
}

pub fn db_to_lin(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

const DN: usize = DenoiseState::FRAME_SIZE; // 480 帧 = 48kHz 下 10ms

pub struct Dsp {
    params: Arc<DspParams>,
    channels: usize,
    /// 噪声门包络与当前增益。
    env: f32,
    gate_gain: f32,
    attack: f32,
    release: f32,
    hold_samples: u32,
    hold: u32,
    // 10ms 块：输入攒满一块就处理，输出总是上一块的结果（固定 10ms 延迟）。
    blk_n: usize,
    blk_in: Vec<Vec<f32>>,
    blk_out: Vec<Vec<f32>>,
    blk_pos: usize,
    denoise_ok: bool,
    dn_states: Vec<Box<DenoiseState<'static>>>,
    dn_tmp: [f32; DN],
    voice: Option<Voice>,
}

impl Dsp {
    pub fn new(params: Arc<DspParams>, channels: usize, sample_rate: u32, is_mic: bool) -> Self {
        let denoise_ok = sample_rate == 48000;
        let n_dn = if denoise_ok { channels } else { 0 };
        let sr = sample_rate as f32;
        let blk_n = Voice::block_frames(sample_rate);
        Self {
            params,
            channels,
            env: 0.0,
            gate_gain: 1.0,
            attack: 1.0 - (-1.0 / (0.0005 * sr)).exp(),  // 0.5ms 开门
            release: 1.0 - (-1.0 / (0.050 * sr)).exp(), // 50ms 关门
            hold_samples: (0.120 * sr) as u32,
            hold: 0,
            blk_n,
            blk_in: vec![vec![0.0; blk_n]; channels],
            blk_out: vec![vec![0.0; blk_n]; channels],
            blk_pos: 0,
            denoise_ok,
            dn_states: (0..n_dn).map(|_| DenoiseState::new()).collect(),
            dn_tmp: [0.0; DN],
            // 回声消除 / 自动增益只对麦克风有意义。处理器构造会分配内存：在这里（非实时线程）建好
            voice: (is_mic && channels <= 2).then(|| Voice::new(sample_rate, channels)),
        }
    }

    /// 就地处理交错样本（f32，±1.0）。
    pub fn process(&mut self, buf: &mut [f32]) {
        let p = &*self.params;
        if p.muted.load(Ordering::Relaxed) {
            buf.fill(0.0);
            return;
        }
        // 先把参数全部读出来，后面的块处理要可变借用 self
        let denoise = self.denoise_ok && p.denoise_enabled.load(Ordering::Relaxed);
        let aec = self.voice.is_some() && p.aec_enabled.load(Ordering::Relaxed);
        let agc = self.voice.is_some() && p.agc_enabled.load(Ordering::Relaxed);
        let gain = f32::from_bits(p.gain_bits.load(Ordering::Relaxed));
        let gate = p.gate_enabled.load(Ordering::Relaxed);
        let thr = f32::from_bits(p.gate_threshold_bits.load(Ordering::Relaxed));
        if !aec && let Some(v) = &mut self.voice {
            v.aec_off();
        }
        if denoise || aec || agc {
            self.block_stage(buf, aec, denoise, agc);
        }

        if (gain - 1.0).abs() > 1e-4 {
            for s in buf.iter_mut() {
                *s = (*s * gain).clamp(-1.0, 1.0);
            }
        }

        if gate {
            let ch = self.channels;
            for frame in buf.chunks_exact_mut(ch) {
                let lvl = frame.iter().fold(0f32, |m, s| m.max(s.abs()));
                let coef = if lvl > self.env { self.attack } else { self.release };
                self.env += (lvl - self.env) * coef;
                let open = if self.env > thr {
                    self.hold = self.hold_samples;
                    true
                } else if self.hold > 0 {
                    self.hold -= 1;
                    true
                } else {
                    false
                };
                let target = if open { 1.0 } else { 0.0 };
                let c = if open { self.attack } else { self.release };
                self.gate_gain += (target - self.gate_gain) * c;
                for s in frame {
                    *s *= self.gate_gain;
                }
            }
        }
    }

    fn block_stage(&mut self, buf: &mut [f32], aec: bool, denoise: bool, agc: bool) {
        let ch = self.channels;
        for frame in buf.chunks_exact_mut(ch) {
            for (c, s) in frame.iter_mut().enumerate() {
                self.blk_in[c][self.blk_pos] = *s;
                *s = self.blk_out[c][self.blk_pos];
            }
            self.blk_pos += 1;
            if self.blk_pos == self.blk_n {
                self.blk_pos = 0;
                self.run_block(aec, denoise, agc);
            }
        }
    }

    fn run_block(&mut self, aec: bool, denoise: bool, agc: bool) {
        let blk = &mut self.blk_in;
        if let Some(v) = &mut self.voice {
            if aec {
                v.aec(blk);
            }
        }
        if denoise {
            for (c, st) in self.dn_states.iter_mut().enumerate() {
                // nnnoiseless 期望 i16 量程的浮点
                for s in blk[c].iter_mut() {
                    *s *= 32768.0;
                }
                st.process_frame(&mut self.dn_tmp, &blk[c]);
                for (d, s) in blk[c].iter_mut().zip(self.dn_tmp.iter()) {
                    *d = s / 32768.0;
                }
            }
        }
        if let Some(v) = &mut self.voice {
            if agc {
                v.agc(blk);
            }
        }
        std::mem::swap(&mut self.blk_in, &mut self.blk_out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_closes_on_silence_and_opens_on_signal() {
        let p = DspParams::new(0.0, true, -40.0, false);
        let mut d = Dsp::new(p, 1, 48000, true);
        let mut quiet = vec![0.001f32; 48000];
        d.process(&mut quiet);
        assert!(quiet[47999].abs() < 1e-5, "门应关闭");
        let mut loud: Vec<f32> = (0..480).map(|i| ((i as f32) * 0.3).sin() * 0.5).collect();
        d.process(&mut loud);
        // 0.5ms 攻击时间：24 个样本后应基本打开
        let tail_peak = loud[100..].iter().fold(0f32, |m, s| m.max(s.abs()));
        assert!(tail_peak > 0.4, "门应打开，峰值 {tail_peak}");
    }

    #[test]
    fn denoise_has_fixed_10ms_delay_and_runs() {
        let p = DspParams::new(0.0, false, -50.0, true);
        let mut d = Dsp::new(p, 2, 48000, true);
        let mut buf: Vec<f32> = (0..DN * 2 * 3).map(|i| ((i / 2) as f32 * 0.05).sin() * 0.3).collect();
        d.process(&mut buf);
        assert!(buf[..DN * 2].iter().all(|s| *s == 0.0), "第一个 10ms 是延迟填充");
        assert!(buf[DN * 2..].iter().any(|s| *s != 0.0), "之后应有输出");
    }

    /// 块处理全关时完全透明、零延迟；系统声音来源下回声消除 / 自动增益不生效。
    #[test]
    fn block_stage_bypassed_when_off_and_for_loopback() {
        let p = DspParams::new(0.0, false, -50.0, false);
        let mut d = Dsp::new(p.clone(), 1, 48000, true);
        let x: Vec<f32> = (0..960).map(|i| (i as f32 * 0.01).sin() * 0.5).collect();
        let mut b = x.clone();
        d.process(&mut b);
        assert_eq!(b, x);

        p.aec_enabled.store(true, Ordering::Relaxed);
        p.agc_enabled.store(true, Ordering::Relaxed);
        let mut lb = Dsp::new(p.clone(), 2, 48000, false);
        let x2: Vec<f32> = (0..1920).map(|i| (i as f32 * 0.01).sin() * 0.5).collect();
        let mut b = x2.clone();
        lb.process(&mut b);
        assert_eq!(b, x2, "系统声音不应经过回声消除 / 自动增益");

        // 麦克风 + 自动增益：固定 10ms 延迟
        p.aec_enabled.store(false, Ordering::Relaxed);
        let mut mic = Dsp::new(p, 1, 48000, true);
        let mut b = x.clone();
        mic.process(&mut b);
        assert!(b[..480].iter().all(|s| *s == 0.0));
    }

    #[test]
    fn gain_and_mute() {
        let p = DspParams::new(6.0, false, 0.0, false);
        let mut d = Dsp::new(p.clone(), 1, 48000, true);
        let mut b = vec![0.25f32];
        d.process(&mut b);
        assert!((b[0] - 0.4988).abs() < 1e-3);
        p.muted.store(true, Ordering::Relaxed);
        let mut b = vec![0.25f32];
        d.process(&mut b);
        assert_eq!(b[0], 0.0);
    }
}
