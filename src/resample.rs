//! 时钟漂移补偿用的分数延迟插值器：多相 Kaiser 加窗 sinc。
//!
//! 为什么不用三次 Hermite：漂移补偿让插值相位缓慢转动（100ppm 约 0.2 秒一圈），
//! Hermite 在半采样相位处 12kHz 衰减约 1dB、18kHz 约 5dB，于是高频（脚步声、金属声）
//! 会随相位周期性起伏。16 抽头 sinc 在任何相位下都平坦到 15kHz，18kHz 仅 -0.3dB，
//! 相位间差异 < 0.01dB；代价是多一点群延迟（缓冲只多预留 2 个采样，实测往返多约 0.07ms）。
//!
//! 系数表在构造时（非实时线程）一次算好；回调里只有两次 16 点点积 + 一次线性插值。

/// 抽头数。插值点位于窗口第 TAPS/2-1 与 TAPS/2 个样本之间。
pub const TAPS: usize = 16;
/// 相位表分辨率；相位之间再做线性插值。
const PHASES: usize = 256;
const BETA: f64 = 6.0;

pub struct SincTable {
    /// (PHASES + 1) 行 × TAPS 列，每行 DC 增益归一为 1。
    coef: Box<[f32]>,
}

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    for k in 1..40 {
        term *= (x / 2.0 / k as f64).powi(2);
        sum += term;
        if term < 1e-12 * sum {
            break;
        }
    }
    sum
}

impl SincTable {
    /// `cutoff`：截止频率占源采样率的比例（0.5 = 奈奎斯特）。
    pub fn new(cutoff: f64) -> Self {
        let mut coef = vec![0f32; (PHASES + 1) * TAPS];
        let half = TAPS as f64 / 2.0;
        let center = half - 1.0;
        let i0b = bessel_i0(BETA);
        for p in 0..=PHASES {
            let frac = p as f64 / PHASES as f64;
            let row = &mut coef[p * TAPS..(p + 1) * TAPS];
            let mut sum = 0.0;
            let mut tmp = [0f64; TAPS];
            for (t, v) in tmp.iter_mut().enumerate() {
                let x = t as f64 - center - frac;
                let sinc = if x.abs() < 1e-12 {
                    2.0 * cutoff
                } else {
                    (2.0 * std::f64::consts::PI * cutoff * x).sin() / (std::f64::consts::PI * x)
                };
                let r = x / half;
                let w = bessel_i0(BETA * (1.0 - r * r).max(0.0).sqrt()) / i0b;
                *v = sinc * w;
                sum += *v;
            }
            for (d, v) in row.iter_mut().zip(tmp) {
                *d = (v / sum) as f32;
            }
        }
        Self { coef: coef.into_boxed_slice() }
    }

    /// 按漂移补偿的名义步长（源率/输出率）选截止：降采样时随比例降低，避免混叠。
    pub fn for_step(step: f64) -> Self {
        Self::new(0.46 * (1.0 / step).min(1.0))
    }

    /// `win`：最旧 → 最新的 TAPS 个样本；`frac` ∈ [0,1)：在 win[TAPS/2-1] 与 win[TAPS/2] 之间的位置。
    #[inline]
    pub fn interp(&self, win: &[f32], frac: f32) -> f32 {
        let pos = frac.clamp(0.0, 1.0) * PHASES as f32;
        let i = (pos as usize).min(PHASES - 1);
        let a = pos - i as f32;
        let r0 = &self.coef[i * TAPS..(i + 1) * TAPS];
        let r1 = &self.coef[(i + 1) * TAPS..(i + 2) * TAPS];
        let (mut s0, mut s1) = (0f32, 0f32);
        for t in 0..TAPS {
            s0 += r0[t] * win[t];
            s1 += r1[t] * win[t];
        }
        s0 + (s1 - s0) * a
    }
}

/// 每声道的插值历史：双写环形缓冲，任何时刻都有一段连续的 TAPS 窗口，推进只需 O(1)。
#[derive(Clone, Copy)]
pub struct History {
    buf: [f32; 2 * TAPS],
    pos: usize,
}

impl Default for History {
    fn default() -> Self {
        Self { buf: [0.0; 2 * TAPS], pos: 0 }
    }
}

impl History {
    #[inline]
    pub fn push(&mut self, x: f32) {
        self.buf[self.pos] = x;
        self.buf[self.pos + TAPS] = x;
        self.pos = (self.pos + 1) % TAPS;
    }
    /// 最旧 → 最新。
    #[inline]
    pub fn window(&self) -> &[f32] {
        &self.buf[self.pos..self.pos + TAPS]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 正弦经插值后的幅度（dB），扫遍输入相位取峰值。
    fn gain_db(tab: &SincTable, f: f64, frac: f32) -> f64 {
        let w = 2.0 * std::f64::consts::PI * f / 48000.0;
        let mut peak = 0f64;
        for k in 0..400 {
            let ph = k as f64 * 0.0157;
            let win: Vec<f32> = (0..TAPS).map(|t| (w * t as f64 + ph).sin() as f32).collect();
            peak = peak.max(tab.interp(&win, frac).abs() as f64);
        }
        20.0 * peak.log10()
    }

    #[test]
    fn flat_and_phase_invariant() {
        let tab = SincTable::new(0.46);
        for &f in &[1000.0, 10000.0, 15000.0, 18000.0] {
            let g: Vec<f64> = [0.0f32, 0.25, 0.5, 0.75].iter().map(|&fr| gain_db(&tab, f, fr)).collect();
            let (lo, hi) = g.iter().fold((f64::MAX, f64::MIN), |(l, h), &x| (l.min(x), h.max(x)));
            assert!(hi - lo < 0.05, "{f}Hz 相位间起伏 {:.3}dB", hi - lo);
            let floor = if f <= 15000.0 { -0.05 } else { -0.5 };
            assert!(lo > floor, "{f}Hz 衰减 {lo:.2}dB");
        }
    }

    #[test]
    fn integer_phase_is_identity() {
        let tab = SincTable::new(0.46);
        let win: Vec<f32> = (0..TAPS).map(|t| t as f32 * 0.01).collect();
        // frac=0 精确落在 win[TAPS/2-1]（线性信号经对称核仍然精确）
        let y = tab.interp(&win, 0.0);
        assert!((y - win[TAPS / 2 - 1]).abs() < 2e-3, "{y}");
    }

    #[test]
    fn history_window_order() {
        let mut h = History::default();
        for i in 0..(TAPS + 3) {
            h.push(i as f32);
        }
        let w = h.window();
        assert_eq!(w[TAPS - 1], (TAPS + 2) as f32);
        assert_eq!(w[0], 3.0);
    }
}
