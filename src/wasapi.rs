//! Windows WASAPI 独占模式输出。
//!
//! 共享模式下声音要经过系统混音引擎，延迟下限是引擎周期（这台电脑上所有设备都是 10 ms）。
//! 独占模式绕过混音引擎、直接把数据交给驱动，周期可以低到设备支持的最小值（常见 2–3 ms）。
//! 代价：占用期间其他程序无法在这个设备上出声，回环采集（发送"系统声音"）也只能拿到静音。

#![allow(unsafe_op_in_unsafe_fn)]

use windows::core::GUID;
use windows::Win32::Media::Audio::{
    eRender, IAudioClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_SHAREMODE_EXCLUSIVE,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, DEVICE_STATE_ACTIVE, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    WAVEFORMATEXTENSIBLE_0,
};
use windows::Win32::Media::KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM;
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED};

const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

/// 设备端的采样格式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleKind {
    F32,
    /// 32 位容器，有效位数 32 或 24（高位对齐）
    I32 { valid: u16 },
    I24Packed,
    I16,
}

impl SampleKind {
    fn container_bits(self) -> u16 {
        match self {
            SampleKind::F32 | SampleKind::I32 { .. } => 32,
            SampleKind::I24Packed => 24,
            SampleKind::I16 => 16,
        }
    }
    fn valid_bits(self) -> u16 {
        match self {
            SampleKind::I32 { valid } => valid,
            k => k.container_bits(),
        }
    }
    fn subformat(self) -> GUID {
        if self == SampleKind::F32 { KSDATAFORMAT_SUBTYPE_IEEE_FLOAT } else { KSDATAFORMAT_SUBTYPE_PCM }
    }
    pub fn label(self) -> String {
        match self {
            SampleKind::F32 => "float32".into(),
            SampleKind::I32 { valid } => format!("int{valid}/32"),
            SampleKind::I24Packed => "int24".into(),
            SampleKind::I16 => "int16".into(),
        }
    }
    /// 优先顺序：高精度在前（独占模式下没有混音引擎做转换，驱动支持什么就只能给什么）。
    pub const ALL: [SampleKind; 5] =
        [SampleKind::F32, SampleKind::I32 { valid: 32 }, SampleKind::I32 { valid: 24 }, SampleKind::I24Packed, SampleKind::I16];
}

pub fn wave_format(rate: u32, ch: u16, kind: SampleKind, mask: u32) -> WAVEFORMATEXTENSIBLE {
    let block = ch * kind.container_bits() / 8;
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE,
            nChannels: ch,
            nSamplesPerSec: rate,
            nAvgBytesPerSec: rate * block as u32,
            nBlockAlign: block,
            wBitsPerSample: kind.container_bits(),
            cbSize: (std::mem::size_of::<WAVEFORMATEXTENSIBLE>() - std::mem::size_of::<WAVEFORMATEX>()) as u16,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 { wValidBitsPerSample: kind.valid_bits() },
        dwChannelMask: mask,
        SubFormat: kind.subformat(),
    }
}

/// 常见声道数的默认声道掩码。
pub fn default_mask(ch: u16) -> u32 {
    match ch {
        1 => 0x4,
        2 => 0x3,
        4 => 0x33,
        6 => 0x3F,
        8 => 0x63F,
        _ => 0,
    }
}

/// 100ns 单位 → 毫秒
fn hns_ms(v: i64) -> f64 {
    v as f64 / 10_000.0
}

/// 只读探测：列出每个播放设备的独占模式最小周期、支持的格式，并试一次独占初始化（不播放）。
pub fn probe_exclusive() -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let res = (|| -> Result<(), String> {
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| e.to_string())?;
            let coll = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE).map_err(|e| e.to_string())?;
            for i in 0..coll.GetCount().map_err(|e| e.to_string())? {
                let Ok(dev) = coll.Item(i) else { continue };
                let name = crate::win::friendly_name(&dev).unwrap_or_else(|| format!("#{i}"));
                out.push(format!("「{name}」"));
                match probe_device(&dev) {
                    Ok(lines) => out.extend(lines.into_iter().map(|l| format!("    {l}"))),
                    Err(e) => out.push(format!("    探测失败：{e}")),
                }
            }
            Ok(())
        })();
        if let Err(e) = res {
            out.push(format!("探测失败：{e}"));
        }
        if hr.is_ok() {
            CoUninitialize();
        }
    }
    out
}

unsafe fn probe_device(dev: &IMMDevice) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    let client: IAudioClient = dev.Activate(CLSCTX_ALL, None).map_err(|e| e.to_string())?;
    let (mut def, mut min) = (0i64, 0i64);
    client.GetDevicePeriod(Some(&mut def), Some(&mut min)).map_err(|e| e.to_string())?;
    let mix = client.GetMixFormat().map_err(|e| e.to_string())?;
    let (mix_rate, mix_ch) = ((*mix).nSamplesPerSec, (*mix).nChannels);
    let mix_mask = if (*mix).wFormatTag == WAVE_FORMAT_EXTENSIBLE {
        (*(mix as *const WAVEFORMATEXTENSIBLE)).dwChannelMask
    } else {
        default_mask(mix_ch)
    };
    CoTaskMemFree(Some(mix as *const _));
    lines.push(format!(
        "设备周期：默认 {:.2} ms，最小 {:.2} ms（独占模式下限）；共享混音格式 {mix_rate} Hz / {mix_ch} 声道",
        hns_ms(def),
        hns_ms(min)
    ));
    let mut supported = Vec::new();
    for rate in [48000u32, 44100, 96000] {
        for ch in [mix_ch, 2] {
            for kind in SampleKind::ALL {
                let mask = if ch == mix_ch { mix_mask } else { default_mask(ch) };
                let f = wave_format(rate, ch, kind, mask);
                let hr = client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, &f.Format, None);
                if hr.is_ok() && hr.0 == 0 && !supported.iter().any(|&(r, c, k)| (r, c, k) == (rate, ch, kind)) {
                    supported.push((rate, ch, kind));
                }
            }
            if ch == 2 && mix_ch == 2 {
                break;
            }
        }
    }
    if supported.is_empty() {
        lines.push("不支持任何常见独占格式（或系统设置里禁止了独占）".into());
        return Ok(lines);
    }
    lines.push(format!(
        "支持的独占格式：{}",
        supported.iter().map(|(r, c, k)| format!("{r}/{c}ch/{}", k.label())).collect::<Vec<_>>().join("，")
    ));
    // 试一次独占初始化（最小周期、事件驱动），不 Start，立即释放
    let (rate, ch, kind) = supported[0];
    let mask = if ch == mix_ch { mix_mask } else { default_mask(ch) };
    let f = wave_format(rate, ch, kind, mask);
    let r = client.Initialize(AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, min, min, &f.Format, None);
    match r {
        Ok(()) => {
            let n = client.GetBufferSize().unwrap_or(0);
            let mut lat = 0i64;
            let _ = client.GetStreamLatency().map(|v| lat = v);
            lines.push(format!(
                "独占初始化成功（{rate}/{ch}ch/{}）：缓冲 {n} 帧 = {:.2} ms，流延迟 {:.2} ms",
                kind.label(),
                n as f64 * 1000.0 / rate as f64,
                hns_ms(lat)
            ));
        }
        Err(e) => {
            let mut s = format!("独占初始化失败：{e}");
            if e.code() == windows::Win32::Media::Audio::AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED {
                let n = client.GetBufferSize().unwrap_or(0);
                s += &format!("（需要对齐到 {n} 帧 = {:.2} ms）", n as f64 * 1000.0 / rate as f64);
            }
            lines.push(s);
        }
    }
    Ok(lines)
}

// ———————————————————————— 独占输出流 ————————————————————————

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    IAudioClock, IAudioRenderClient, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED,
    AUDCLNT_E_DEVICE_INVALIDATED,
};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, WaitForSingleObject,
};

/// 独占流实际用的参数。
#[derive(Clone, Debug)]
pub struct ExclusiveInfo {
    pub device: String,
    pub rate: u32,
    pub ch: usize,
    pub kind: SampleKind,
    /// 每次事件要写满的帧数（= 设备周期）
    pub period_frames: u32,
}

impl ExclusiveInfo {
    pub fn describe(&self) -> String {
        tf!(
            "独占模式：「{}」{} Hz / {} 声道 / {}，周期 {:.2} ms（{} 帧）",
            "Exclusive mode: \"{}\" {} Hz / {} ch / {}, period {:.2} ms ({} frames)",
            self.device,
            self.rate,
            self.ch,
            self.kind.label(),
            self.period_frames as f64 * 1000.0 / self.rate as f64,
            self.period_frames
        )
    }
}

/// 渲染线程报告给调用方的事件。
pub enum ExclusiveEvent {
    /// 唤醒晚于 1.5 个周期（相当于 xrun）
    Late,
    /// 设备被拔出 / 禁用，或渲染出错：流已停止
    Fatal(String),
    /// 近 1 秒驱动里排队数据的平均深度（写入位置 − 播放位置，微秒），即真实的输出排队延迟
    QueueDepth(u32),
}

/// 持有期间独占设备并持续渲染。Drop 即停止、释放设备。
pub struct ExclusiveOutput {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    pub info: ExclusiveInfo,
}

impl Drop for ExclusiveOutput {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// 以独占模式打开播放设备（`device_name` = None 为默认设备），优先用 `prefer_rate`。
/// `make_render(rate, ch)` 在渲染线程里调用一次，得到每周期调用的渲染函数（交错 f32、`ch` 声道）。
pub fn open_exclusive<M, R, E>(
    device_name: Option<String>,
    prefer_rate: u32,
    make_render: M,
    on_event: E,
) -> Result<ExclusiveOutput, String>
where
    M: FnOnce(u32, usize) -> R + Send + 'static,
    R: FnMut(&mut [f32]) + 'static,
    E: FnMut(ExclusiveEvent) + Send + 'static,
{
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let (tx, rx) = std::sync::mpsc::channel::<Result<ExclusiveInfo, String>>();
    let thread = std::thread::Builder::new()
        .name("wasapi-exclusive".into())
        .spawn(move || unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            let mut task = 0u32;
            let mmcss = AvSetMmThreadCharacteristicsW(windows::core::w!("Pro Audio"), &mut task).ok();
            let tx2 = tx.clone();
            if let Err(e) = run_exclusive(device_name.as_deref(), prefer_rate, make_render, on_event, &stop2, &tx2) {
                let _ = tx.send(Err(e));
            }
            if let Some(h) = mmcss {
                let _ = AvRevertMmThreadCharacteristics(h);
            }
            if hr.is_ok() {
                CoUninitialize();
            }
        })
        .map_err(|e| e.to_string())?;
    match rx.recv_timeout(std::time::Duration::from_secs(3)) {
        Ok(Ok(info)) => Ok(ExclusiveOutput { stop, thread: Some(thread), info }),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => {
            stop.store(true, Ordering::Relaxed);
            Err(crate::i18n::tr("打开独占模式超时", "Timed out opening exclusive mode").into())
        }
    }
}

/// 选一个设备支持的独占格式：采样率优先 `prefer_rate`，声道优先设备混音格式的声道数，再试立体声。
unsafe fn pick_format(client: &IAudioClient, prefer_rate: u32) -> Result<(u32, u16, SampleKind, u32), String> {
    let mix = client.GetMixFormat().map_err(|e| e.to_string())?;
    let (mix_rate, mix_ch) = ((*mix).nSamplesPerSec, (*mix).nChannels);
    let mix_mask = if (*mix).wFormatTag == WAVE_FORMAT_EXTENSIBLE {
        (*(mix as *const WAVEFORMATEXTENSIBLE)).dwChannelMask
    } else {
        default_mask(mix_ch)
    };
    CoTaskMemFree(Some(mix as *const _));
    let mut rates = vec![prefer_rate, mix_rate, 48000, 44100, 96000];
    rates.dedup();
    let mut chans = vec![mix_ch, 2];
    chans.dedup();
    for &rate in &rates {
        for &ch in &chans {
            let mask = if ch == mix_ch { mix_mask } else { default_mask(ch) };
            for kind in SampleKind::ALL {
                let f = wave_format(rate, ch, kind, mask);
                let hr = client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, &f.Format, None);
                if hr.0 == 0 {
                    return Ok((rate, ch, kind, mask));
                }
            }
        }
    }
    Err(crate::i18n::tr(
        "设备不支持常见的独占格式（或系统声音设置里没有勾选「允许应用程序独占控制该设备」）",
        "Device supports no common exclusive format (or \"Allow applications to take exclusive control\" is off)",
    )
    .into())
}

unsafe fn run_exclusive<M, R, E>(
    device_name: Option<&str>,
    prefer_rate: u32,
    make_render: M,
    mut on_event: E,
    stop: &AtomicBool,
    tx: &std::sync::mpsc::Sender<Result<ExclusiveInfo, String>>,
) -> Result<(), String>
where
    M: FnOnce(u32, usize) -> R,
    R: FnMut(&mut [f32]),
    E: FnMut(ExclusiveEvent),
{
    let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| e.to_string())?;
    let (dev, fname) = crate::win::find_render_device(&en, device_name)?;
    let mut client: IAudioClient = dev.Activate(CLSCTX_ALL, None).map_err(|e| e.to_string())?;
    let (rate, ch, kind, mask) = pick_format(&client, prefer_rate)?;
    let fmt = wave_format(rate, ch, kind, mask);
    let (mut def, mut min) = (0i64, 0i64);
    client.GetDevicePeriod(Some(&mut def), Some(&mut min)).map_err(|e| e.to_string())?;
    let init = |c: &IAudioClient, period: i64| {
        c.Initialize(AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, period, period, &fmt.Format, None)
    };
    if let Err(e) = init(&client, min) {
        if e.code() != AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED {
            return Err(explain(e));
        }
        // 驱动要求缓冲按它的块大小对齐：按它给的帧数换算周期，换一个新的客户端重来
        let n = client.GetBufferSize().map_err(|e| e.to_string())?;
        let period = (10_000_000.0 * n as f64 / rate as f64 + 0.5) as i64;
        client = dev.Activate(CLSCTX_ALL, None).map_err(|e| e.to_string())?;
        init(&client, period).map_err(explain)?;
    }
    let event = CreateEventW(None, false, false, PCWSTR::null()).map_err(|e| e.to_string())?;
    let result = (|| -> Result<(), String> {
        client.SetEventHandle(event).map_err(|e| e.to_string())?;
        let n = client.GetBufferSize().map_err(|e| e.to_string())?;
        let render_client: IAudioRenderClient = client.GetService().map_err(|e| e.to_string())?;
        let clock: Option<IAudioClock> = client.GetService().ok();
        let freq = clock.as_ref().and_then(|c| c.GetFrequency().ok()).unwrap_or(0);
        let chn = ch as usize;
        let mut render = make_render(rate, chn);
        let mut scratch = vec![0f32; n as usize * chn];
        let bytes_per_frame = fmt.Format.nBlockAlign as usize;
        // 先填一个周期的静音，再启动
        let p = render_client.GetBuffer(n).map_err(|e| e.to_string())?;
        let _ = p;
        render_client.ReleaseBuffer(n, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32).map_err(|e| e.to_string())?;
        let mut written: u64 = n as u64;
        client.Start().map_err(|e| e.to_string())?;
        let _ = tx.send(Ok(ExclusiveInfo { device: fname, rate, ch: chn, kind, period_frames: n }));

        let period_us = n as u64 * 1_000_000 / rate as u64;
        let mut last_wake = 0u64;
        let mut timeouts = 0u32;
        let (mut depth_sum, mut depth_n, mut depth_t0) = (0u64, 0u64, 0u64);
        while !stop.load(Ordering::Relaxed) {
            if WaitForSingleObject(event, 500) != WAIT_OBJECT_0 {
                timeouts += 1;
                if timeouts >= 4 {
                    let msg = crate::i18n::tr("独占输出 2 秒没有响应", "Exclusive output stopped responding for 2 s").to_string();
                    on_event(ExclusiveEvent::Fatal(msg.clone()));
                    return Err(msg);
                }
                continue;
            }
            timeouts = 0;
            let now = crate::protocol::now_us();
            if last_wake != 0 && now - last_wake > period_us * 3 / 2 {
                on_event(ExclusiveEvent::Late);
            }
            last_wake = now;
            // 写满一个周期
            let ptr = match render_client.GetBuffer(n) {
                Ok(p) => p,
                Err(e) => {
                    let msg = if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                        crate::i18n::tr("播放设备已断开或被禁用", "Playback device was removed or disabled").to_string()
                    } else {
                        e.to_string()
                    };
                    on_event(ExclusiveEvent::Fatal(msg.clone()));
                    return Err(msg);
                }
            };
            render(&mut scratch);
            write_samples(&scratch, ptr, n as usize * bytes_per_frame, kind);
            if let Err(e) = render_client.ReleaseBuffer(n, 0) {
                let msg = e.to_string();
                on_event(ExclusiveEvent::Fatal(msg.clone()));
                return Err(msg);
            }
            written += n as u64;
            // 真实排队深度：已写入 − 已播放（IAudioClock 位置）
            if let Some(c) = &clock
                && freq > 0
            {
                let mut pos = 0u64;
                if c.GetPosition(&mut pos, None).is_ok() {
                    let w_us = written * 1_000_000 / rate as u64;
                    let p_us = (pos as u128 * 1_000_000 / freq as u128) as u64;
                    depth_sum += w_us.saturating_sub(p_us);
                    depth_n += 1;
                }
                if depth_t0 == 0 {
                    depth_t0 = now;
                    // 第一个样本立刻上报，免得统计里头一秒的输出延迟显示 0
                    if depth_n > 0 {
                        on_event(ExclusiveEvent::QueueDepth((depth_sum / depth_n) as u32));
                    }
                }
                if now - depth_t0 >= 1_000_000 && depth_n > 0 {
                    on_event(ExclusiveEvent::QueueDepth((depth_sum / depth_n) as u32));
                    depth_sum = 0;
                    depth_n = 0;
                    depth_t0 = now;
                }
            }
        }
        let _ = client.Stop();
        Ok(())
    })();
    let _ = CloseHandle(event);
    result
}

fn explain(e: windows::core::Error) -> String {
    use windows::Win32::Media::Audio::{AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED};
    if e.code() == AUDCLNT_E_DEVICE_IN_USE {
        tf!("设备正被其他程序独占使用：{e}", "Device is in exclusive use by another app: {e}")
    } else if e.code() == AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED {
        tf!(
            "系统设置禁止独占（声音设置 → 设备属性 → 高级 → 允许应用程序独占控制该设备）：{e}",
            "Exclusive mode is disabled for this device (Sound settings → Properties → Advanced → Allow applications to take exclusive control): {e}"
        )
    } else {
        e.to_string()
    }
}

/// 交错 f32 → 设备格式，写入 WASAPI 缓冲。
unsafe fn write_samples(src: &[f32], dst: *mut u8, dst_bytes: usize, kind: SampleKind) {
    let out = std::slice::from_raw_parts_mut(dst, dst_bytes);
    convert_samples(src, out, kind);
}

/// 交错 f32 → 设备格式字节（小端）。单独拆出来便于测试。
pub fn convert_samples(src: &[f32], out: &mut [u8], kind: SampleKind) {
    match kind {
        SampleKind::F32 => {
            for (s, o) in src.iter().zip(out.chunks_exact_mut(4)) {
                o.copy_from_slice(&s.to_le_bytes());
            }
        }
        SampleKind::I32 { valid } => {
            for (s, o) in src.iter().zip(out.chunks_exact_mut(4)) {
                let c = s.clamp(-1.0, 1.0) as f64;
                let v: i32 = if valid >= 32 {
                    (c * 2147483647.0).round() as i32
                } else {
                    // 有效位高位对齐，低位补零
                    ((c * 8388607.0).round() as i32) << 8
                };
                o.copy_from_slice(&v.to_le_bytes());
            }
        }
        SampleKind::I24Packed => {
            for (s, o) in src.iter().zip(out.chunks_exact_mut(3)) {
                let v = (s.clamp(-1.0, 1.0) as f64 * 8388607.0).round() as i32;
                o.copy_from_slice(&v.to_le_bytes()[..3]);
            }
        }
        SampleKind::I16 => {
            for (s, o) in src.iter().zip(out.chunks_exact_mut(2)) {
                let v = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
                o.copy_from_slice(&v.to_le_bytes());
            }
        }
    }
}
