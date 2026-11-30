//! 麦克风语音处理：回声消除（AEC3）与自动增益（AGC2），基于纯 Rust 的 WebRTC 音频处理（sonora）。
//!
//! 回声消除需要"远端参考"——扬声器正在放什么。这里的参考是**本程序接收端正在播放的声音**：
//! 接收端输出回调把最终播放的样本（下混为单声道）写进一个全局环形缓冲 [`EchoBus`]，
//! 发送端在处理麦克风时从中读取。所以它能消除的是"这台电脑用 LatRelay 收听、
//! 同时又用麦克风发送"时，扬声器漏进麦克风的那部分；别的程序放的声音不在参考里，消不掉。
//!
//! 两者都按 10ms 块处理，和 RNNoise 降噪共用同一个块（见 dsp.rs），开几个都只多 10ms。
//! 全部关闭时不经过这里，零开销、零延迟。

use sonora::config::{AdaptiveDigital, EchoCanceller, GainController2, MaxProcessingRate, Pipeline};
use sonora::{AudioProcessing, Config, StreamConfig};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::LazyLock;

const BUS_CAP: usize = 1 << 15; // 48kHz 下约 0.68 秒
const BUS_MASK: u64 = BUS_CAP as u64 - 1;

/// 接收端 → 发送端的回声参考（单写单读，无锁）。
pub struct EchoBus {
    buf: Box<[AtomicU32]>,
    write: AtomicU64,
    rate: AtomicU32,
    readers: AtomicU32,
}

static BUS: LazyLock<EchoBus> = LazyLock::new(|| EchoBus {
    buf: (0..BUS_CAP).map(|_| AtomicU32::new(0)).collect(),
    write: AtomicU64::new(0),
    rate: AtomicU32::new(0),
    readers: AtomicU32::new(0),
});

pub fn bus() -> &'static EchoBus {
    &BUS
}

impl EchoBus {
    /// 有发送端开着回声消除时才需要写；否则接收端只多一次原子读。
    #[inline]
    pub fn wanted(&self) -> bool {
        self.readers.load(Ordering::Relaxed) > 0
    }

    /// 接收端输出回调调用：交错样本下混为单声道写入。
    #[inline]
    pub fn write_interleaved(&self, rate: u32, data: &[f32], ch: usize) {
        if !self.wanted() || ch == 0 {
            return;
        }
        if self.rate.load(Ordering::Relaxed) != rate {
            self.rate.store(rate, Ordering::Relaxed);
        }
        let w = self.write.load(Ordering::Relaxed);
        let k = 1.0 / ch as f32;
        let mut n = 0u64;
        for f in data.chunks_exact(ch) {
            let m = f.iter().sum::<f32>() * k;
            self.buf[((w + n) & BUS_MASK) as usize].store(m.to_bits(), Ordering::Relaxed);
            n += 1;
        }
        self.write.store(w + n, Ordering::Release);
    }
}

/// 读端游标。持有期间接收端会写参考信号。
struct EchoReader {
    pos: u64,
    last_w: u64,
}

impl EchoReader {
    fn new() -> Self {
        BUS.readers.fetch_add(1, Ordering::Relaxed);
        Self { pos: u64::MAX, last_w: u64::MAX }
    }

    /// 读 `out.len()` 个参考样本，返回参考采样率（0 = 接收端没在播放，out 全零）。
    /// 跟在写端最新数据之后读；两端时钟漂移或卡顿时跳到最新处（AEC3 会自己重新估计延迟）。
    fn read(&mut self, out: &mut [f32]) -> u32 {
        let n = out.len() as u64;
        let w = BUS.write.load(Ordering::Acquire);
        let rate = BUS.rate.load(Ordering::Relaxed);
        let stalled = w == self.last_w;
        self.last_w = w;
        if rate == 0 || w < n || stalled {
            out.fill(0.0);
            return 0;
        }
        let want = w - n;
        if self.pos == u64::MAX || self.pos > want || want - self.pos > 2 * n {
            self.pos = want;
        }
        for (i, o) in out.iter_mut().enumerate() {
            *o = f32::from_bits(BUS.buf[((self.pos + i as u64) & BUS_MASK) as usize].load(Ordering::Relaxed));
        }
        self.pos += n;
        rate
    }
}

impl Drop for EchoReader {
    fn drop(&mut self) {
        BUS.readers.fetch_sub(1, Ordering::Relaxed);
    }
}

/// 默认内部按 32kHz 处理会砍掉 16kHz 以上；按 48kHz 三频带处理，保留全频带。
fn full_band() -> Pipeline {
    Pipeline { maximum_internal_processing_rate: MaxProcessingRate::Rate48kHz, ..Default::default() }
}

fn aec_apm(cap_rate: u32, ch: u16, ref_rate: u32) -> AudioProcessing {
    AudioProcessing::builder()
        .config(Config { echo_canceller: Some(EchoCanceller::default()), pipeline: full_band(), ..Default::default() })
        .capture_config(StreamConfig::new(cap_rate, ch))
        .render_config(StreamConfig::new(ref_rate, 1))
        .build()
}

fn agc_apm(rate: u32, ch: u16) -> AudioProcessing {
    AudioProcessing::builder()
        .config(Config {
            gain_controller2: Some(GainController2 {
                adaptive_digital: Some(AdaptiveDigital {
                    // 起始增益别太大，免得刚开麦时一声巨响；上限 30dB 足够把小声的耳麦拉起来
                    initial_gain_db: 6.0,
                    max_gain_db: 30.0,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            pipeline: full_band(),
            ..Default::default()
        })
        .capture_config(StreamConfig::new(rate, ch))
        .build()
}

/// 一个 10ms 块上的 AEC / AGC。两个处理器都在构造时（非实时线程）建好。
pub struct Voice {
    rate: u32,
    ch: usize,
    aec: AudioProcessing,
    aec_ref_rate: u32,
    agc: AudioProcessing,
    reader: Option<EchoReader>,
    ref_buf: Vec<f32>,
    ref_out: Vec<f32>,
    tmp: Vec<Vec<f32>>,
}

impl Voice {
    pub fn block_frames(rate: u32) -> usize {
        (rate / 100) as usize
    }

    pub fn new(rate: u32, ch: usize) -> Self {
        let ch = ch.clamp(1, 2);
        let n = Self::block_frames(rate);
        Self {
            rate,
            ch,
            aec: aec_apm(rate, ch as u16, 48000),
            aec_ref_rate: 48000,
            agc: agc_apm(rate, ch as u16),
            reader: None,
            ref_buf: vec![0.0; 48000 / 100 * 4],
            ref_out: vec![0.0; 48000 / 100 * 4],
            tmp: vec![vec![0.0; n]; ch],
        }
    }

    /// 回声消除：`block[c]` 为第 c 声道的 rate/100 个样本，就地改写。
    pub fn aec(&mut self, block: &mut [Vec<f32>]) {
        let reader = self.reader.get_or_insert_with(EchoReader::new);
        // 参考信号按接收端的输出采样率取 10ms
        let rr = BUS.rate.load(Ordering::Relaxed);
        let rr = if (8000..=192000).contains(&rr) { rr } else { self.aec_ref_rate };
        if rr != self.aec_ref_rate {
            // 接收端换了输出采样率（少见）：重建一次
            self.aec = aec_apm(self.rate, self.ch as u16, rr);
            self.aec_ref_rate = rr;
            self.ref_buf.resize((rr / 100) as usize, 0.0);
            self.ref_out.resize((rr / 100) as usize, 0.0);
        }
        let rn = (rr / 100) as usize;
        reader.read(&mut self.ref_buf[..rn]);
        let _ = self.aec.process_render_f32(&[&self.ref_buf[..rn]], &mut [&mut self.ref_out[..rn]]);
        run(&mut self.aec, block, &mut self.tmp);
    }

    /// 关掉回声消除时调用：不再让接收端写参考。
    pub fn aec_off(&mut self) {
        self.reader = None;
    }

    pub fn agc(&mut self, block: &mut [Vec<f32>]) {
        run(&mut self.agc, block, &mut self.tmp);
    }

    #[cfg(test)]
    fn process(&mut self, block: &mut [Vec<f32>], aec: bool, agc: bool) {
        if aec {
            self.aec(block);
        } else {
            self.aec_off();
        }
        if agc {
            self.agc(block);
        }
    }
}

fn run(apm: &mut AudioProcessing, block: &mut [Vec<f32>], tmp: &mut [Vec<f32>]) {
    let ok = {
        let src: [&[f32]; 2] = [&block[0], block.get(1).map(|v| v.as_slice()).unwrap_or(&[])];
        let (a, b) = tmp.split_at_mut(1);
        let n = block.len();
        let mut dst: [&mut [f32]; 2] = [&mut a[0], b.first_mut().map(|v| v.as_mut_slice()).unwrap_or(&mut [])];
        apm.process_capture_f32(&src[..n], &mut dst[..n]).is_ok()
    };
    if ok {
        for (b, t) in block.iter_mut().zip(tmp.iter()) {
            b.copy_from_slice(t);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// 回声参考是全局的：碰它的测试必须串行，否则会互相写乱参考信号。
    static SERIAL: Mutex<()> = Mutex::new(());
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        SERIAL.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
    }

    struct Noise(u64);
    impl Noise {
        fn next(&mut self) -> f32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            ((self.0 >> 40) as f32 / (1u64 << 23) as f32) - 1.0
        }
    }

    /// 模拟"接收端播放 far，麦克风以 delay_ms 延迟、gain 增益收到它（再加上 near 近端人声）"，
    /// 返回 (输入回声能量, 输出能量) 在后 3 秒、近端静音段上的 dB 差。
    fn run_echo(far: &[f32], near: &[f32], delay_ms: usize, gain: f32) -> (f32, Vec<f32>) {
        let mut v = Voice::new(48000, 1);
        let n = Voice::block_frames(48000);
        let delay = 48 * delay_ms;
        let blocks = far.len() / n;
        let (mut e_in, mut e_out) = (0f64, 0f64);
        let mut out_all = Vec::with_capacity(far.len());
        for b in 0..blocks {
            let r = b * n..(b + 1) * n;
            // 接收端以 32 帧回调写参考
            for c in far[r.clone()].chunks(32) {
                bus().write_interleaved(48000, c, 1);
            }
            let mic: Vec<f32> = r
                .clone()
                .map(|i| gain * if i >= delay { far[i - delay] } else { 0.0 } + near.get(i).copied().unwrap_or(0.0))
                .collect();
            let mut blk = vec![mic.clone()];
            v.process(&mut blk, true, false);
            if b + 300 >= blocks && rms(&near[r.clone().start.min(near.len())..r.end.min(near.len())]) < 1e-4 {
                e_in += mic.iter().map(|x| (*x as f64).powi(2)).sum::<f64>();
                e_out += blk[0].iter().map(|x| (*x as f64).powi(2)).sum::<f64>();
            }
            out_all.extend_from_slice(&blk[0]);
        }
        ((10.0 * (e_out / e_in.max(1e-20)).log10()) as f32, out_all)
    }

    /// 麦克风 = 接收端输出的延迟衰减拷贝：收敛后回声应被压低 15dB 以上。
    #[test]
    fn aec_removes_echo_of_receiver_output() {
        let _g = serial();
        let mut nz = Noise(0x1234_5678_9abc_def1);
        let far: Vec<f32> = (0..48000 * 12)
            .map(|i| {
                let active = ((i as f32 / 48000.0) * 9.4).sin() > -0.3;
                (if active { 0.3 } else { 0.001 }) * nz.next()
            })
            .collect();
        let (atten, _) = run_echo(&far, &[], 40, 0.3);
        assert!(atten < -15.0, "回声只压低了 {atten:.1}dB");
    }

    #[test]
    fn reader_unregisters_on_drop() {
        let _g = serial();
        let mut v = Voice::new(48000, 1);
        let before = BUS.readers.load(Ordering::Relaxed);
        v.process(&mut [vec![0.0; 480]], true, false);
        assert_eq!(BUS.readers.load(Ordering::Relaxed), before + 1);
        v.process(&mut [vec![0.0; 480]], false, false);
        assert_eq!(BUS.readers.load(Ordering::Relaxed), before);
    }

    fn load_speech() -> Option<Vec<f32>> {
        let p = std::env::var("LATRELAY_SPEECH").ok()?;
        let b = std::fs::read(p).ok()?;
        // 48kHz 单声道 f32 WAV：找 data 块
        let i = b.windows(4).position(|w| w == b"data")? + 8;
        Some(b[i..].chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect())
    }

    /// 真人声（macOS `say` 合成）：远端语音的回声 + 近端说话。
    /// LATRELAY_SPEECH=speech.wav cargo test --release voice::tests::speech -- --ignored --nocapture
    #[test]
    #[ignore]
    fn speech_aec_and_agc() {
        let _g = serial();
        let sp = load_speech().expect("设置 LATRELAY_SPEECH 指向 48kHz 单声道 f32 WAV");
        // 远端：语音循环 3 遍；近端：最后 1/4 时间插入一段较小的说话（双讲）
        let far: Vec<f32> = sp.iter().cycle().take(sp.len() * 3).map(|x| x * 0.8).collect();
        let (atten, _) = run_echo(&far, &[], 35, 0.4);
        println!("语音回声压低 {atten:.1}dB");
        let mut near = vec![0f32; far.len()];
        let q = far.len() * 3 / 4;
        for (i, x) in sp.iter().take(far.len() - q).enumerate() {
            near[q + i] = x * 0.3;
        }
        let (_, out) = run_echo(&far, &near, 35, 0.4);
        let seg = q + 48000..q + 48000 * 4;
        let keep = 20.0 * (rms(&out[seg.clone()]) / rms(&near[seg])).log10();
        println!("双讲时近端人声保留 {keep:.1}dB");

        // AGC：-30dB 左右的小声语音
        let mut v = Voice::new(48000, 1);
        let quiet: Vec<f32> = sp.iter().cycle().take(sp.len() * 2).map(|x| x * 0.05).collect();
        let mut out = Vec::new();
        for c in quiet.chunks_exact(480) {
            let mut b = vec![c.to_vec()];
            v.process(&mut b, false, true);
            out.extend_from_slice(&b[0]);
        }
        let h = quiet.len() / 2;
        let g = 20.0 * (rms(&out[h..]) / rms(&quiet[h..])).log10();
        let peak = out.iter().fold(0f32, |m, x| m.max(x.abs()));
        println!("AGC：输入 {:.1}dBFS → 增益 {g:+.1}dB，峰值 {peak:.2}", 20.0 * rms(&quiet[h..]).log10());
        assert!(atten < -15.0 && g > 6.0 && peak <= 1.0);
    }

    /// 每块耗时（release 下才有意义）：cargo test --release voice::tests::bench -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench() {
        let _g = serial();
        let mut nz = Noise(7);
        for ch in [1usize, 2] {
            let mut v = Voice::new(48000, ch);
            let n = Voice::block_frames(48000);
            let ref_blk: Vec<f32> = (0..n).map(|_| 0.3 * nz.next()).collect();
            let mut worst = 0u128;
            let t0 = std::time::Instant::now();
            let iters = 2000;
            for _ in 0..iters {
                bus().write_interleaved(48000, &ref_blk, 1);
                let mut b = vec![ref_blk.clone(); ch];
                let t = std::time::Instant::now();
                v.process(&mut b, true, true);
                worst = worst.max(t.elapsed().as_micros());
            }
            let avg = t0.elapsed().as_micros() / iters;
            println!("{ch} 声道：平均 {avg}µs / 10ms 块，最坏 {worst}µs");
        }
    }
}
