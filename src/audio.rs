//! 音频设备枚举与流构建（基于 cpal：macOS = CoreAudio，Windows = WASAPI）。
//!
//! 所有回调统一成 f32 交错样本，内部做格式转换；缓冲区优先使用用户指定的小尺寸，
//! 设备不支持时退回默认值，保证"能出声"优先于"最低延迟"。

use crate::i18n::tr;
use anyhow::{anyhow, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait};
use cpal::{
    BufferSize, Data, Device, FromSample, InputCallbackInfo, OutputCallbackInfo, Sample,
    SampleFormat, Stream, StreamConfig, SupportedBufferSize, SupportedStreamConfig,
};

/// 发送端可选的音源。
#[derive(Clone, Debug, PartialEq)]
pub struct SourceEntry {
    /// 设备名（持久化用）。
    pub name: String,
    /// true = 播放设备的回环采集（"系统声音"）。
    pub loopback: bool,
    pub is_default: bool,
}

impl SourceEntry {
    pub fn label(&self) -> String {
        let d = if self.is_default { tr("（默认）", " (default)") } else { "" };
        if self.loopback {
            tf!("[系统声音] {}{}", "[System audio] {}{}", self.name, d)
        } else {
            tf!("[麦克风] {}{}", "[Mic] {}{}", self.name, d)
        }
    }
}

/// 流错误是否致命（需要重建流）。
/// xrun（系统报告的回调超时/欠载）、默认设备自动改路、实时优先级被拒都只是通知，
/// 流仍在运行——为它们重建流反而会制造真正的断音。
pub fn is_fatal(e: &cpal::Error) -> bool {
    !matches!(
        e.kind(),
        cpal::ErrorKind::Xrun | cpal::ErrorKind::DeviceChanged | cpal::ErrorKind::RealtimeDenied
    )
}

pub fn host() -> cpal::Host {
    cpal::default_host()
}

fn dev_name(d: &Device) -> String {
    d.description()
        .map(|x| x.name().to_string())
        .unwrap_or_else(|_| d.to_string())
}

pub fn list_sources() -> Vec<SourceEntry> {
    let h = host();
    let def_in = h.default_input_device().map(|d| dev_name(&d));
    let def_out = h.default_output_device().map(|d| dev_name(&d));
    let mut v = Vec::new();
    // 系统声音（回环）放在最前：电竞场景最常用的是"把游戏声音传到另一台设备"。
    if let Ok(outs) = h.output_devices() {
        for d in outs {
            let name = dev_name(&d);
            v.push(SourceEntry {
                is_default: Some(&name) == def_out.as_ref(),
                name,
                loopback: true,
            });
        }
    }
    if let Ok(ins) = h.input_devices() {
        for d in ins {
            let name = dev_name(&d);
            v.push(SourceEntry {
                is_default: Some(&name) == def_in.as_ref(),
                name,
                loopback: false,
            });
        }
    }
    v.sort_by_key(|e| (!e.loopback, !e.is_default));
    v
}

pub fn list_outputs() -> Vec<(String, bool)> {
    let h = host();
    let def = h.default_output_device().map(|d| dev_name(&d));
    h.output_devices()
        .map(|it| {
            it.map(|d| {
                let n = dev_name(&d);
                let is_def = Some(&n) == def.as_ref();
                (n, is_def)
            })
            .collect()
        })
        .unwrap_or_default()
}

pub fn host_default_input_name() -> Option<String> {
    host().default_input_device().map(|d| dev_name(&d))
}

pub fn default_output_name() -> Option<String> {
    host().default_output_device().map(|d| dev_name(&d))
}

/// 常见虚拟声卡（用作"虚拟麦克风"）的名字特征。
pub fn is_virtual_cable(name: &str) -> bool {
    let n = name.to_lowercase();
    ["cable", "blackhole", "vb-audio", "voicemeeter", "virtual", "loopback", "soundflower"]
        .iter()
        .any(|k| n.contains(k))
}

/// 按名字选设备：先找完全一致的；没有时，若只有一个设备名包含它（不分大小写）就用那个。
fn pick(devs: Vec<Device>, n: &str) -> Option<Device> {
    let names: Vec<String> = devs.iter().map(dev_name).collect();
    let i = pick_index(&names, n)?;
    devs.into_iter().nth(i)
}

fn pick_index(names: &[String], n: &str) -> Option<usize> {
    names.iter().position(|x| x == n).or_else(|| {
        let key = n.to_lowercase();
        let mut hits = (0..names.len()).filter(|&i| names[i].to_lowercase().contains(&key));
        match (hits.next(), hits.next()) {
            (Some(i), None) => Some(i),
            _ => None,
        }
    })
}

pub fn find_output(name: Option<&str>) -> Result<Device> {
    let h = host();
    match name {
        None => h.default_output_device().ok_or_else(|| anyhow!("{}", tr("没有默认播放设备", "No default playback device"))),
        Some(n) => pick(h.output_devices()?.collect(), n)
            .ok_or_else(|| anyhow!(tf!("找不到播放设备：{n}", "Playback device not found: {n}"))),
    }
}

pub fn find_input(name: Option<&str>) -> Result<Device> {
    let h = host();
    match name {
        None => h.default_input_device().ok_or_else(|| anyhow!("{}", tr("没有默认输入设备", "No default input device"))),
        Some(n) => pick(h.input_devices()?.collect(), n)
            .ok_or_else(|| anyhow!(tf!("找不到输入设备：{n}", "Input device not found: {n}"))),
    }
}

pub fn device_name(d: &Device) -> String {
    dev_name(d)
}

fn pick_buffer(sup: &SupportedStreamConfig, frames: u32) -> BufferSize {
    if frames == 0 {
        return BufferSize::Default;
    }
    match sup.buffer_size() {
        SupportedBufferSize::Range { min, max } => BufferSize::Fixed(frames.clamp(*min, *max)),
        SupportedBufferSize::Unknown => BufferSize::Fixed(frames),
    }
}

pub struct OpenedStream {
    pub stream: Stream,
    pub config: StreamConfig,
}

/// 先按要求的缓冲帧数建流，失败再用设备默认缓冲重试一次。`build` 拿到最终配置去建流。
fn open_with_fallback<E: std::fmt::Display>(
    sup: &SupportedStreamConfig,
    buffer_frames: u32,
    fail_prefix: &str,
    mut build: impl FnMut(StreamConfig) -> std::result::Result<Stream, E>,
) -> Result<OpenedStream> {
    let mut attempts = vec![pick_buffer(sup, buffer_frames)];
    if attempts[0] != BufferSize::Default {
        attempts.push(BufferSize::Default);
    }
    let mut last_err = None;
    for bs in attempts {
        let mut config = sup.config();
        config.buffer_size = bs;
        match build(config) {
            Ok(stream) => return Ok(OpenedStream { stream, config }),
            Err(e) => {
                log::warn(&format!("{fail_prefix} (buffer {bs:?}) {}", humanize_os_error(&e.to_string())));
                last_err = Some(e);
            }
        }
    }
    Err(anyhow!("{fail_prefix}{}", last_err.map(|e| humanize_os_error(&e.to_string())).unwrap_or_default()))
}

/// cpal 在 Windows 上对 AUDCLNT 错误只给出 "OS Error -2004287478 (FormatMessageW() returned error 317)"
/// 这种看不懂的文字；把常见的几个换成人话（保留原始码，方便查）。
pub fn humanize_os_error(s: &str) -> String {
    // AUDCLNT_E_DEVICE_IN_USE = 0x8889000A = -2004287478
    if s.contains("-2004287478") || s.contains("0x8889000A") {
        return tf!(
            "设备正被其他程序独占使用（AUDCLNT_E_DEVICE_IN_USE），关掉占用它的程序或换个输出设备",
            "The device is in exclusive use by another app (AUDCLNT_E_DEVICE_IN_USE); close that app or pick another output"
        );
    }
    s.to_string()
}

/// 打开采集流。`loopback = true` 时 `device` 应为播放设备（cpal 会自动启用回环：
/// Windows 走 WASAPI loopback，macOS 14.2+ 走 Core Audio Process Tap）。
/// `make_cb` 收到实际格式（采样率、声道），返回真正的数据回调；
/// 固定缓冲失败时会用默认缓冲重新调用一次。
pub fn open_input<M, F>(
    device: &Device,
    loopback: bool,
    buffer_frames: u32,
    make_cb: M,
    on_error: impl FnMut(cpal::Error) + Send + 'static + Clone,
) -> Result<OpenedStream>
where
    M: Fn(u32, usize) -> F,
    F: FnMut(&[f32], &InputCallbackInfo) + Send + 'static,
{
    let sup = if loopback {
        device.default_output_config()
    } else {
        device.default_input_config()
    }
    .context(tr("读取设备默认格式失败", "Failed to read device default format"))?;
    let format = sup.sample_format();
    open_with_fallback(&sup, buffer_frames, tr("打开采集流失败：", "Failed to open capture stream: "), |config| {
        let mut on_data = make_cb(config.sample_rate, config.channels as usize);
        let mut scratch: Vec<f32> = Vec::with_capacity(16384 * config.channels.max(1) as usize);
        device.build_input_stream_raw(
            config,
            format,
            move |data: &Data, info: &InputCallbackInfo| {
                scratch.clear();
                convert_in(data, &mut scratch);
                on_data(&scratch, info);
            },
            on_error.clone(),
            Some(std::time::Duration::from_secs(5)),
        )
    })
}

/// 打开播放流。`make_render` 收到实际的输出格式（采样率、声道），返回真正的渲染闭包。
pub fn open_output<M, R>(
    device: &Device,
    buffer_frames: u32,
    make_render: M,
    on_error: impl FnMut(cpal::Error) + Send + 'static + Clone,
) -> Result<OpenedStream>
where
    M: Fn(u32, usize) -> R,
    R: FnMut(&mut [f32], &OutputCallbackInfo) + Send + 'static,
{
    let sup = device
        .default_output_config()
        .context(tr("读取播放设备默认格式失败", "Failed to read playback device default format"))?;
    let format = sup.sample_format();
    open_with_fallback(&sup, buffer_frames, tr("打开播放流失败：", "Failed to open playback stream: "), |config| {
        let mut render = make_render(config.sample_rate, config.channels as usize);
        let mut scratch: Vec<f32> = vec![0.0; 16384 * config.channels.max(1) as usize];
        device.build_output_stream_raw(
            config,
            format,
            move |data: &mut Data, info: &OutputCallbackInfo| {
                let n = data.len();
                if scratch.len() < n {
                    scratch.resize(n, 0.0); // 仅在设备突然给出超大缓冲时发生
                }
                let buf = &mut scratch[..n];
                render(buf, info);
                convert_out(buf, data);
            },
            on_error.clone(),
            Some(std::time::Duration::from_secs(5)),
        )
    })
}

fn convert_in(data: &Data, out: &mut Vec<f32>) {
    fn conv<T: Sample + cpal::SizedSample>(d: &Data, out: &mut Vec<f32>)
    where
        f32: FromSample<T>,
    {
        if let Some(s) = d.as_slice::<T>() {
            out.extend(s.iter().map(|x| f32::from_sample(*x)));
        }
    }
    match data.sample_format() {
        SampleFormat::F32 => {
            if let Some(s) = data.as_slice::<f32>() {
                out.extend_from_slice(s);
            }
        }
        SampleFormat::I16 => conv::<i16>(data, out),
        SampleFormat::I32 => conv::<i32>(data, out),
        SampleFormat::U16 => conv::<u16>(data, out),
        SampleFormat::U8 => conv::<u8>(data, out),
        SampleFormat::I8 => conv::<i8>(data, out),
        SampleFormat::F64 => conv::<f64>(data, out),
        SampleFormat::U32 => conv::<u32>(data, out),
        _ => {}
    }
}

fn convert_out(src: &[f32], data: &mut Data) {
    fn conv<T: Sample + cpal::SizedSample + FromSample<f32>>(src: &[f32], d: &mut Data) {
        if let Some(s) = d.as_slice_mut::<T>() {
            for (o, i) in s.iter_mut().zip(src) {
                *o = T::from_sample(*i);
            }
        }
    }
    match data.sample_format() {
        SampleFormat::F32 => {
            if let Some(s) = data.as_slice_mut::<f32>() {
                s.copy_from_slice(&src[..s.len()]);
            }
        }
        SampleFormat::I16 => conv::<i16>(src, data),
        SampleFormat::I32 => conv::<i32>(src, data),
        SampleFormat::U16 => conv::<u16>(src, data),
        SampleFormat::U8 => conv::<u8>(src, data),
        SampleFormat::I8 => conv::<i8>(src, data),
        SampleFormat::F64 => conv::<f64>(src, data),
        SampleFormat::U32 => conv::<u32>(src, data),
        _ => {}
    }
}

pub mod log {
    pub fn warn(msg: &str) {
        eprintln!("[warn] {msg}");
    }
}

#[cfg(test)]
mod tests {
    use super::pick_index;

    #[test]
    fn device_name_matching() {
        let names: Vec<String> = ["扬声器 (3- INZONE H6 Air)", "Realtek Digital Output (Realtek(R) Audio)", "Virtual Speakers (Virtual Speakers for AudioRelay)", "Virtual Mic"]
            .iter().map(|s| s.to_string()).collect();
        assert_eq!(pick_index(&names, "Virtual Mic"), Some(3), "完全一致优先");
        assert_eq!(pick_index(&names, "realtek"), Some(1), "唯一的部分匹配，不分大小写");
        assert_eq!(pick_index(&names, "INZONE"), Some(0));
        assert_eq!(pick_index(&names, "Virtual"), None, "有歧义时不猜");
        assert_eq!(pick_index(&names, "不存在"), None);
    }
}
