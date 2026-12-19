//! WASAPI Low Audio Latency Engine.
//! Combines two proven GitHub techniques:
//! 1. `spddl/LowAudioLatency` & `miniant-git/REAL`: Uses `IAudioClient3::InitializeSharedAudioStream`
//!    with `minPeriodInFrames` to lower the shared-mode Windows audio engine buffer period.
//! 2. `SpriteOvO/AirPodsDesktop`: Maintains an ultra-low-overhead event-driven WASAPI silent stream
//!    (`AUDCLNT_BUFFERFLAGS_SILENT`) so AirPods never enter Bluetooth power-saving sleep, eliminating
//!    audio wake-up latency and cut-off initial syllables without hijacking SMTC media controls.

use crate::audio_guard::{find_target_stereo_render, get_default_render_endpoint, ComGuard};
use crate::config::AppConfig;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    IAudioClient3, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    WAVEFORMATEX,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows_core::PCWSTR;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LowLatencyStatus {
    pub enabled: bool,
    pub active: bool,
    pub mode: String, // "IAudioClient3 最小周期 + 静音保活" | "WASAPI 静音保活" | "等待目标设备" | "已停止"
    pub target_device_id: Option<String>,
    pub target_device_name: Option<String>,
    pub sample_rate: u32,
    pub default_period_ms: f64,
    pub min_period_ms: f64,
    pub current_period_ms: f64,
    pub last_error: Option<String>,
}

impl Default for LowLatencyStatus {
    fn default() -> Self {
        Self {
            enabled: false,
            active: false,
            mode: "已停止".to_string(),
            target_device_id: None,
            target_device_name: None,
            sample_rate: 0,
            default_period_ms: 0.0,
            min_period_ms: 0.0,
            current_period_ms: 0.0,
            last_error: None,
        }
    }
}

pub struct LowLatencyEngine {
    status: Arc<Mutex<LowLatencyStatus>>,
    config: Arc<Mutex<AppConfig>>,
    rebind_flag: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LowLatencyEngine {
    pub fn start(initial_cfg: AppConfig) -> Self {
        let status = Arc::new(Mutex::new(LowLatencyStatus {
            enabled: initial_cfg.low_audio_latency,
            ..Default::default()
        }));
        let config = Arc::new(Mutex::new(initial_cfg));
        let rebind_flag = Arc::new(AtomicBool::new(true));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let st_clone = Arc::clone(&status);
        let cfg_clone = Arc::clone(&config);
        let rebind_clone = Arc::clone(&rebind_flag);
        let stop_clone = Arc::clone(&stop_flag);

        let handle = thread::Builder::new()
            .name("wasapi-low-latency".to_string())
            .spawn(move || {
                engine_thread_loop(st_clone, cfg_clone, rebind_clone, stop_clone);
            })
            .ok();

        Self {
            status,
            config,
            rebind_flag,
            stop_flag,
            handle,
        }
    }

    pub fn update_config(&self, cfg: AppConfig) {
        if let Ok(mut guard) = self.config.lock() {
            *guard = cfg;
        }
        self.rebind_flag.store(true, Ordering::SeqCst);
    }

    pub fn trigger_rebind(&self) {
        self.rebind_flag.store(true, Ordering::SeqCst);
    }

    pub fn status(&self) -> LowLatencyStatus {
        self.status
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.rebind_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for LowLatencyEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

fn select_target(cfg: &AppConfig) -> Option<(String, String)> {
    if cfg.low_latency_scope == "default_output" {
        get_default_render_endpoint()
    } else {
        find_target_stereo_render(cfg)
    }
}

fn engine_thread_loop(
    status: Arc<Mutex<LowLatencyStatus>>,
    config: Arc<Mutex<AppConfig>>,
    rebind_flag: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
) {
    let _com = ComGuard::init_mta();

    while !stop_flag.load(Ordering::Relaxed) {
        rebind_flag.store(false, Ordering::SeqCst);
        let cfg = config.lock().map(|c| c.clone()).unwrap_or_default();

        if !cfg.low_audio_latency {
            if let Ok(mut s) = status.lock() {
                *s = LowLatencyStatus {
                    enabled: false,
                    active: false,
                    mode: "已关闭".to_string(),
                    ..Default::default()
                };
            }
            sleep_interruptible(Duration::from_millis(400), &rebind_flag, &stop_flag);
            continue;
        }

        let target = select_target(&cfg);
        let Some((dev_id, dev_name)) = target else {
            if let Ok(mut s) = status.lock() {
                *s = LowLatencyStatus {
                    enabled: true,
                    active: false,
                    mode: "等待 AirPods 音频连接...".to_string(),
                    ..Default::default()
                };
            }
            sleep_interruptible(Duration::from_millis(1200), &rebind_flag, &stop_flag);
            continue;
        };

        // Run silent low-latency stream until device disconnects, config changes, or stop requested
        if let Err(err) = run_silent_stream(
            &dev_id,
            &dev_name,
            &status,
            &config,
            &rebind_flag,
            &stop_flag,
        ) {
            if let Ok(mut s) = status.lock() {
                s.enabled = true;
                s.active = false;
                s.mode = "等待重试".to_string();
                s.last_error = Some(err);
            }
            sleep_interruptible(Duration::from_millis(1500), &rebind_flag, &stop_flag);
        }
    }
}

fn sleep_interruptible(dur: Duration, rebind: &AtomicBool, stop: &AtomicBool) {
    let steps = (dur.as_millis() / 50).max(1);
    for _ in 0..steps {
        if stop.load(Ordering::Relaxed) || rebind.load(Ordering::Relaxed) {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

struct CoTaskMemPtr<T>(*mut T);
impl<T> Drop for CoTaskMemPtr<T> {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CoTaskMemFree(Some(self.0 as *const _));
            }
        }
    }
}

struct OwnedHandle(HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

fn frames_to_ms(frames: u32, sample_rate: u32) -> f64 {
    if sample_rate == 0 {
        return 0.0;
    }
    ((frames as f64) * 1000.0 / (sample_rate as f64) * 100.0).round() / 100.0
}

fn run_silent_stream(
    dev_id: &str,
    dev_name: &str,
    status: &Arc<Mutex<LowLatencyStatus>>,
    config: &Arc<Mutex<AppConfig>>,
    rebind_flag: &Arc<AtomicBool>,
    stop_flag: &Arc<AtomicBool>,
) -> Result<(), String> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("创建 MMDeviceEnumerator 失败: {e}"))?;

        let wide_id: Vec<u16> = dev_id.encode_utf16().chain(std::iter::once(0)).collect();
        let device: IMMDevice = enumerator
            .GetDevice(PCWSTR(wide_id.as_ptr()))
            .map_err(|e| format!("获取音频设备失败: {e}"))?;

        let audio_client: IAudioClient3 = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("激活 IAudioClient3 失败: {e}"))?;

        let mix_fmt_raw: *mut WAVEFORMATEX = audio_client
            .GetMixFormat()
            .map_err(|e| format!("获取 MixFormat 失败: {e}"))?;
        let mix_fmt = CoTaskMemPtr(mix_fmt_raw);
        let sample_rate = (*mix_fmt.0).nSamplesPerSec;

        let mut default_frames = 0u32;
        let mut fundamental_frames = 0u32;
        let mut min_frames = 0u32;
        let mut max_frames = 0u32;

        let period_ok = audio_client
            .GetSharedModeEnginePeriod(
                mix_fmt.0,
                &mut default_frames,
                &mut fundamental_frames,
                &mut min_frames,
                &mut max_frames,
            )
            .is_ok();

        let used_min_period: bool;
        if period_ok && min_frames > 0 {
            if audio_client
                .InitializeSharedAudioStream(
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    min_frames,
                    mix_fmt.0,
                    None,
                )
                .is_ok()
            {
                used_min_period = true;
            } else {
                // Fallback to standard shared-mode silent stream (keep-alive)
                audio_client
                    .Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        0,
                        0,
                        mix_fmt.0,
                        None,
                    )
                    .map_err(|e| format!("初始化 WASAPI 共享流失败: {e}"))?;
                used_min_period = false;
            }
        } else {
            audio_client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    0,
                    0,
                    mix_fmt.0,
                    None,
                )
                .map_err(|e| format!("初始化 WASAPI 静音流失败: {e}"))?;
            used_min_period = false;
        }

        // Query actual current period after initialization
        let mut current_frames = if used_min_period {
            min_frames
        } else {
            default_frames
        };
        let mut cur_fmt_ptr: *mut WAVEFORMATEX = std::ptr::null_mut();
        if audio_client
            .GetCurrentSharedModeEnginePeriod(&mut cur_fmt_ptr, &mut current_frames)
            .is_ok()
        {
            let _free_cur = CoTaskMemPtr(cur_fmt_ptr);
        }

        let event = OwnedHandle(
            CreateEventW(None, false, false, PCWSTR::null())
                .map_err(|e| format!("创建同步事件失败: {e}"))?,
        );

        audio_client
            .SetEventHandle(event.0)
            .map_err(|e| format!("绑定事件句柄失败: {e}"))?;

        let buffer_frames = audio_client
            .GetBufferSize()
            .map_err(|e| format!("获取缓冲区大小失败: {e}"))?;

        let render_client: IAudioRenderClient = audio_client
            .GetService()
            .map_err(|e| format!("获取 IAudioRenderClient 失败: {e}"))?;

        // Pre-fill initial buffer with silence
        let _ptr = render_client
            .GetBuffer(buffer_frames)
            .map_err(|e| format!("获取初始音频缓冲区失败: {e}"))?;
        render_client
            .ReleaseBuffer(buffer_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
            .map_err(|e| format!("提交初始静音帧失败: {e}"))?;

        audio_client
            .Start()
            .map_err(|e| format!("启动 WASAPI 低延迟流失败: {e}"))?;

        let mode_label = if used_min_period && min_frames < default_frames {
            "IAudioClient3 最小周期 + 静音保活"
        } else if used_min_period {
            "IAudioClient3 锁定周期 + 静音保活"
        } else {
            "WASAPI 静音保活 (防止休眠)"
        };

        if let Ok(mut s) = status.lock() {
            *s = LowLatencyStatus {
                enabled: true,
                active: true,
                mode: mode_label.to_string(),
                target_device_id: Some(dev_id.to_string()),
                target_device_name: Some(dev_name.to_string()),
                sample_rate,
                default_period_ms: frames_to_ms(default_frames, sample_rate),
                min_period_ms: frames_to_ms(min_frames, sample_rate),
                current_period_ms: frames_to_ms(current_frames, sample_rate),
                last_error: None,
            };
        }

        let mut check_counter = 0u32;
        while !stop_flag.load(Ordering::Relaxed) && !rebind_flag.load(Ordering::Relaxed) {
            let wait = WaitForSingleObject(event.0, 200);
            if wait == WAIT_OBJECT_0 {
                let padding = match audio_client.GetCurrentPadding() {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = audio_client.Stop();
                        return Err(format!("设备已断开或失效: {e}"));
                    }
                };
                let avail = buffer_frames.saturating_sub(padding);
                if avail > 0 {
                    match render_client.GetBuffer(avail) {
                        Ok(_) => {
                            if let Err(e) = render_client
                                .ReleaseBuffer(avail, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
                            {
                                let _ = audio_client.Stop();
                                return Err(format!("写入静音帧失败: {e}"));
                            }
                        }
                        Err(e) => {
                            let _ = audio_client.Stop();
                            return Err(format!("音频流中断: {e}"));
                        }
                    }
                }
            }

            // Periodically verify target hasn't changed (e.g. default device changed or AirPods reconnected)
            check_counter = check_counter.wrapping_add(1);
            if check_counter % 150 == 0 {
                if let Ok(cfg) = config.lock() {
                    if !cfg.low_audio_latency {
                        break;
                    }
                    if let Some((new_id, _)) = select_target(&cfg) {
                        if new_id != dev_id {
                            break;
                        }
                    } else {
                        break;
                    }
                }
            }
        }

        let _ = audio_client.Stop();
        Ok(())
    }
}

/// One-shot diagnostic probe of `IAudioClient3` period capabilities on a render endpoint.
pub fn probe_render_capabilities(dev_id: &str) -> Result<(u32, f64, f64, f64), String> {
    let _com = ComGuard::init_mta();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("{e}"))?;
        let wide_id: Vec<u16> = dev_id.encode_utf16().chain(std::iter::once(0)).collect();
        let device = enumerator
            .GetDevice(PCWSTR(wide_id.as_ptr()))
            .map_err(|e| format!("{e}"))?;
        let audio_client: IAudioClient3 = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("{e}"))?;
        let mix_fmt = CoTaskMemPtr(audio_client.GetMixFormat().map_err(|e| format!("{e}"))?);
        let sr = (*mix_fmt.0).nSamplesPerSec;
        let mut def_f = 0;
        let mut fund_f = 0;
        let mut min_f = 0;
        let mut max_f = 0;
        audio_client
            .GetSharedModeEnginePeriod(mix_fmt.0, &mut def_f, &mut fund_f, &mut min_f, &mut max_f)
            .map_err(|e| format!("{e}"))?;
        Ok((
            sr,
            frames_to_ms(def_f, sr),
            frames_to_ms(min_f, sr),
            frames_to_ms(max_f, sr),
        ))
    }
}
