//! Windows 专用的低延迟手段。
//!
//! ## 音频引擎周期最小化（IAudioClient3）
//! Windows 共享模式音频引擎默认以 10ms 为一个处理周期，这同时决定了：
//! - 普通播放（包括游戏本身）的混音粒度；
//! - WASAPI 回环采集每次交付数据的粒度；
//! - cpal 共享模式流的回调周期。
//!
//! 只要有任何一个客户端用 `IAudioClient3::InitializeSharedAudioStream` 申请更小的周期，
//! 引擎就会以该周期运行（前提是驱动支持：Windows 10+ 自带的 HDAudio 驱动通常支持 128 帧≈2.67ms；
//! 厂商驱动、HDMI、虚拟声卡常常只支持 10ms，此时这一步不起作用）。
//! 我们在目标设备上开一个只输出静音的小流来"撑住"最小周期，然后再打开真正的采集/播放流。

#![cfg(windows)]
#![allow(unsafe_op_in_unsafe_fn)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

use windows::core::PCWSTR;
use windows::Win32::Devices::Properties::DEVPKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, PROPERTYKEY, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioClient3, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    DEVICE_STATE_ACTIVE, WAVEFORMATEX,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_LPWSTR;

#[derive(Clone, Debug, Default)]
pub struct EngineInfo {
    pub note: String,
    pub device: String,
    pub default_period_frames: u32,
    pub min_period_frames: u32,
    pub active_period_frames: u32,
    pub sample_rate: u32,
}

/// 持有期间，目标设备的音频引擎以最小周期运行。Drop 即恢复。
pub struct EnginePeriodGuard {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    pub info: EngineInfo,
}

impl Drop for EnginePeriodGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// 在名为 `device_name`（None = 默认播放设备）的播放端点上开一个持续输出静音的流。
/// `minimize = true` 时用 IAudioClient3 申请最小引擎周期；失败则依次退回当前周期、默认周期、
/// 传统 IAudioClient::Initialize——无论如何都保证静音保活流存在（回环在无声时不断流）。
pub fn keep_engine_alive(device_name: Option<String>, minimize: bool) -> Result<EnginePeriodGuard, String> {
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel::<Result<EngineInfo, String>>();
    let stop2 = stop.clone();
    let thread = std::thread::Builder::new()
        .name("engine-period".into())
        .spawn(move || unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            let result = run_silent_stream(device_name.as_deref(), minimize, &stop2, &tx);
            if let Err(e) = result {
                let _ = tx.send(Err(e));
            }
            if hr.is_ok() {
                CoUninitialize();
            }
        })
        .map_err(|e| e.to_string())?;
    match rx.recv_timeout(std::time::Duration::from_secs(3)) {
        Ok(Ok(info)) => Ok(EnginePeriodGuard {
            stop,
            thread: Some(thread),
            info,
        }),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => {
            stop.store(true, Ordering::Relaxed);
            Err(crate::i18n::tr("初始化音频引擎超时", "Audio engine init timed out").into())
        }
    }
}

pub(crate) unsafe fn friendly_name(dev: &IMMDevice) -> Option<String> {
    let store = dev.OpenPropertyStore(STGM_READ).ok()?;
    let key = &DEVPKEY_Device_FriendlyName as *const _ as *const PROPERTYKEY;
    let mut pv = store.GetValue(key).ok()?;
    let inner = &pv.Anonymous.Anonymous;
    let out = if inner.vt == VT_LPWSTR {
        let p = inner.Anonymous.pwszVal;
        PCWSTR(p.0).to_string().ok()
    } else {
        None
    };
    let _ = PropVariantClear(&mut pv);
    out
}

pub(crate) unsafe fn find_render_device(
    en: &IMMDeviceEnumerator,
    name: Option<&str>,
) -> Result<(IMMDevice, String), String> {
    if let Some(name) = name {
        let coll = en
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .map_err(|e| e.to_string())?;
        let n = coll.GetCount().map_err(|e| e.to_string())?;
        for i in 0..n {
            if let Ok(d) = coll.Item(i) {
                if let Some(fname) = friendly_name(&d) {
                    if fname == name {
                        return Ok((d, fname));
                    }
                }
            }
        }
        return Err(tf!("找不到播放设备：{name}", "Playback device not found: {name}"));
    }
    let d = en
        .GetDefaultAudioEndpoint(eRender, eConsole)
        .map_err(|e| e.to_string())?;
    let fname = friendly_name(&d).unwrap_or_else(|| crate::i18n::tr("默认设备", "Default device").into());
    Ok((d, fname))
}

unsafe fn run_silent_stream(
    device_name: Option<&str>,
    minimize: bool,
    stop: &AtomicBool,
    tx: &std::sync::mpsc::Sender<Result<EngineInfo, String>>,
) -> Result<(), String> {
    let en: IMMDeviceEnumerator =
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| e.to_string())?;
    let (dev, fname) = find_render_device(&en, device_name)?;
    let client: IAudioClient3 = dev
        .Activate(CLSCTX_ALL, None)
        .map_err(|e| tf!("此系统不支持 IAudioClient3：{e}", "IAudioClient3 not supported on this system: {e}"))?;
    let fmt: *mut WAVEFORMATEX = client.GetMixFormat().map_err(|e| e.to_string())?;
    let mut default_p = 0u32;
    let mut fundamental = 0u32;
    let mut min_p = 0u32;
    let mut max_p = 0u32;
    let res = (|| -> Result<(u32, u32, String), String> {
        let rate = (*fmt).nSamplesPerSec;
        let have_periods = client
            .GetSharedModeEnginePeriod(fmt, &mut default_p, &mut fundamental, &mut min_p, &mut max_p)
            .is_ok();
        // 依次尝试的周期：最小（若要求）→ 当前引擎周期（可能已被其他程序锁定）→ 默认
        let mut tries: Vec<u32> = Vec::new();
        if have_periods {
            if minimize {
                tries.push(min_p);
            }
            let mut cur_fmt: *mut WAVEFORMATEX = std::ptr::null_mut();
            let mut cur_p = 0u32;
            if client
                .GetCurrentSharedModeEnginePeriod(&mut cur_fmt, &mut cur_p)
                .is_ok()
            {
                if !cur_fmt.is_null() {
                    CoTaskMemFree(Some(cur_fmt as *const _));
                }
                if cur_p > 0 && !tries.contains(&cur_p) {
                    tries.push(cur_p);
                }
            }
            if !tries.contains(&default_p) {
                tries.push(default_p);
            }
        }
        let mut last = String::new();
        for p in &tries {
            match client.InitializeSharedAudioStream(AUDCLNT_STREAMFLAGS_EVENTCALLBACK, *p, fmt, None) {
                Ok(()) => {
                    let note = if minimize && *p != min_p {
                        tf!("最小周期不可用（{last}），已退回", "min period unavailable ({last}), fell back")
                    } else {
                        String::new()
                    };
                    return Ok((*p, rate, note));
                }
                Err(e) => last = e.to_string(),
            }
        }
        // 最后手段：传统共享模式初始化（仅保活，不改变周期）
        client
            .Initialize(
                windows::Win32::Media::Audio::AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                0,
                0,
                fmt,
                None,
            )
            .map_err(|e| {
                let raw = e.to_string();
                let e = crate::audio::humanize_os_error(&raw);
                if raw == last {
                    tf!("静音保活流初始化失败：{e}", "Silent keep-alive stream init failed: {e}")
                } else {
                    tf!("静音保活流初始化失败：{e}（之前：{last}）", "Silent keep-alive stream init failed: {e} (before: {last})")
                }
            })?;
        Ok((default_p, rate, crate::i18n::tr("仅保活（IAudioClient3 不可用）", "keep-alive only (IAudioClient3 unavailable)").into()))
    })();
    CoTaskMemFree(Some(fmt as *const _));
    let (active, rate, note) = res?;

    let event = CreateEventW(None, false, false, PCWSTR::null()).map_err(|e| e.to_string())?;
    let run = (|| -> Result<(), String> {
        client.SetEventHandle(event).map_err(|e| e.to_string())?;
        let buf_frames = client.GetBufferSize().map_err(|e| e.to_string())?;
        let render: IAudioRenderClient = client.GetService().map_err(|e| e.to_string())?;
        client.Start().map_err(|e| e.to_string())?;
        let _ = tx.send(Ok(EngineInfo {
            note,
            device: fname,
            default_period_frames: default_p,
            min_period_frames: min_p,
            active_period_frames: active,
            sample_rate: rate,
        }));
        while !stop.load(Ordering::Relaxed) {
            if WaitForSingleObject(event, 200) != WAIT_OBJECT_0 {
                continue;
            }
            let pad = client.GetCurrentPadding().unwrap_or(buf_frames);
            let n = buf_frames.saturating_sub(pad);
            if n == 0 {
                continue;
            }
            if render.GetBuffer(n).is_ok() {
                let _ = render.ReleaseBuffer(n, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32);
            }
        }
        let _ = client.Stop();
        Ok(())
    })();
    let _ = CloseHandle(event);
    run
}

/// GUI 版本以 windows 子系统编译（无黑框）；从命令行运行 CLI 时挂回父控制台以便输出。
///
/// windows 子系统的程序从控制台启动时没有标准输出句柄，光 AttachConsole 不够：
/// 还要把 stdout/stderr 指到控制台（CONOUT$）。已经被重定向（> 文件、管道）的句柄保持不动。
pub fn attach_parent_console() {
    use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::Console::{
        AttachConsole, GetStdHandle, SetConsoleOutputCP, SetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE,
        STD_OUTPUT_HANDLE,
    };
    unsafe {
        let unset = |h: windows::core::Result<HANDLE>| h.map(|h| h.is_invalid() || h.0.is_null()).unwrap_or(true);
        let need_out = unset(GetStdHandle(STD_OUTPUT_HANDLE));
        let need_err = unset(GetStdHandle(STD_ERROR_HANDLE));
        if AttachConsole(ATTACH_PARENT_PROCESS).is_err() {
            return;
        }
        // 中文输出按 UTF-8 显示
        let _ = SetConsoleOutputCP(65001);
        if !(need_out || need_err) {
            return;
        }
        let name: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
        if let Ok(h) = CreateFileW(
            windows::core::PCWSTR(name.as_ptr()),
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        ) {
            if need_out {
                let _ = SetStdHandle(STD_OUTPUT_HANDLE, h);
            }
            if need_err {
                let _ = SetStdHandle(STD_ERROR_HANDLE, h);
            }
        }
    }
}

/// 提升进程优先级到"高"，降低被游戏进程抢占的概率。
pub fn raise_process_priority() {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, SetPriorityClass, HIGH_PRIORITY_CLASS,
    };
    unsafe {
        let _ = SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS);
    }
}
