//! Windows Core Audio endpoint inspection, auto-disable microphone guard,
//! active microphone session monitor, and real-time `IMMNotificationClient` watcher.

use crate::config::AppConfig;
use crate::policy_config::{is_access_denied, PolicyConfig};
use serde::{Deserialize, Serialize};
use std::sync::mpsc::Sender;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;
use std::time::Duration;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, MAX_PATH};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, AudioSessionStateActive, EDataFlow, ERole,
    IAudioSessionControl2, IAudioSessionManager2, IMMDevice, IMMDeviceEnumerator,
    IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator, DEVICE_STATE,
    DEVICE_STATE_ACTIVE, DEVICE_STATE_DISABLED, DEVICE_STATE_NOTPRESENT, DEVICE_STATE_UNPLUGGED,
    DEVICE_STATEMASK_ALL,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;
use windows_core::{implement, Interface, PCWSTR, PWSTR};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioEndpointInfo {
    pub id: String,
    pub name: String,
    pub flow: String, // "capture" | "render"
    pub state: String, // "active" | "disabled" | "unplugged" | "not_present"
    pub is_default: bool,
    pub is_target: bool,
    pub is_handsfree: bool,
    pub is_muted: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveMicSession {
    pub pid: u32,
    pub process_name: String,
    pub endpoint_name: String,
    pub is_target_mic: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GuardActionReport {
    pub disabled_endpoints: Vec<String>,
    pub restored_endpoints: Vec<String>,
    pub muted_endpoints: Vec<String>,
    pub switched_default_mic_to: Option<String>,
    pub needs_elevation: bool,
    pub errors: Vec<String>,
}

pub struct ComGuard(bool);

impl ComGuard {
    pub fn init_mta() -> Self {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            Self(hr.is_ok())
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

fn pwstr_to_string_and_free(pw: PWSTR) -> String {
    if pw.is_null() {
        return String::new();
    }
    let s = unsafe { pw.to_string().unwrap_or_default() };
    unsafe {
        CoTaskMemFree(Some(pw.0 as *const _));
    }
    s
}

fn get_device_id(device: &IMMDevice) -> String {
    unsafe {
        match device.GetId() {
            Ok(pw) => pwstr_to_string_and_free(pw),
            Err(_) => String::new(),
        }
    }
}

fn get_device_friendly_name(device: &IMMDevice) -> String {
    unsafe {
        let Ok(store) = device.OpenPropertyStore(STGM_READ) else {
            return String::from("(未知设备)");
        };
        let Ok(pv) = store.GetValue(&PKEY_Device_FriendlyName) else {
            return String::from("(未知设备)");
        };
        let s = pv.to_string();
        if s.trim().is_empty() {
            String::from("(未命名音频设备)")
        } else {
            s
        }
    }
}

fn state_to_str(state: DEVICE_STATE) -> &'static str {
    if state == DEVICE_STATE_ACTIVE {
        "active"
    } else if state == DEVICE_STATE_DISABLED {
        "disabled"
    } else if state == DEVICE_STATE_UNPLUGGED {
        "unplugged"
    } else if state == DEVICE_STATE_NOTPRESENT {
        "not_present"
    } else {
        "unknown"
    }
}

pub fn is_handsfree_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.contains("hands-free")
        || lower.contains("hands free")
        || lower.contains("ag audio")
        || lower.contains("免提")
        || lower.contains("headset")
        || lower.contains("头戴式耳机")
}

fn get_default_endpoint_id(enumerator: &IMMDeviceEnumerator, flow: EDataFlow) -> Option<String> {
    unsafe {
        let dev = enumerator.GetDefaultAudioEndpoint(flow, eConsole).ok()?;
        let id = get_device_id(&dev);
        if id.is_empty() {
            None
        } else {
            Some(id)
        }
    }
}

fn get_endpoint_mute(device: &IMMDevice) -> Option<bool> {
    unsafe {
        let vol: IAudioEndpointVolume = device.Activate(CLSCTX_ALL, None).ok()?;
        vol.GetMute().ok().map(|b| b.as_bool())
    }
}

fn set_endpoint_mute(device: &IMMDevice, mute: bool) -> Result<(), String> {
    unsafe {
        let vol: IAudioEndpointVolume = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("激活 IAudioEndpointVolume 失败: {e}"))?;
        vol.SetMute(mute, std::ptr::null())
            .map_err(|e| format!("设置静音状态失败: {e}"))
    }
}

/// Enumerates all render & capture audio endpoints (Active, Disabled, Unplugged).
pub fn enumerate_endpoints(cfg: &AppConfig) -> Result<Vec<AudioEndpointInfo>, String> {
    let _com = ComGuard::init_mta();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("创建 MMDeviceEnumerator 失败: {e}"))?;

        let default_render = get_default_endpoint_id(&enumerator, eRender);
        let default_capture = get_default_endpoint_id(&enumerator, eCapture);

        let mut list = Vec::new();
        let mask = DEVICE_STATE(
            DEVICE_STATE_ACTIVE.0 | DEVICE_STATE_DISABLED.0 | DEVICE_STATE_UNPLUGGED.0,
        );

        for (flow, flow_str, default_id) in [
            (eCapture, "capture", &default_capture),
            (eRender, "render", &default_render),
        ] {
            let Ok(coll) = enumerator.EnumAudioEndpoints(flow, mask) else {
                continue;
            };
            let count = coll.GetCount().unwrap_or(0);
            for i in 0..count {
                let Ok(dev) = coll.Item(i) else { continue };
                let id = get_device_id(&dev);
                let name = get_device_friendly_name(&dev);
                let state = dev.GetState().unwrap_or(DEVICE_STATE_NOTPRESENT);
                let is_target = cfg.matches_target(&name);
                let is_hf = is_handsfree_name(&name) || (flow == eCapture && is_target);
                let is_muted = if state == DEVICE_STATE_ACTIVE {
                    get_endpoint_mute(&dev)
                } else {
                    None
                };

                list.push(AudioEndpointInfo {
                    is_default: default_id.as_deref() == Some(id.as_str()),
                    id,
                    name,
                    flow: flow_str.to_string(),
                    state: state_to_str(state).to_string(),
                    is_target,
                    is_handsfree: is_hf,
                    is_muted,
                });
            }
        }

        // Sort: target devices first, then active, then by name
        list.sort_by(|a, b| {
            b.is_target
                .cmp(&a.is_target)
                .then_with(|| (a.state != "active").cmp(&(b.state != "active")))
                .then_with(|| a.flow.cmp(&b.flow))
                .then_with(|| a.name.cmp(&b.name))
        });

        Ok(list)
    }
}

/// Finds the best active AirPods Stereo (non-Hands-Free) render endpoint for Low Audio Latency.
pub fn find_target_stereo_render(cfg: &AppConfig) -> Option<(String, String)> {
    let endpoints = enumerate_endpoints(cfg).ok()?;
    // Prefer active target render that is NOT hands-free
    if let Some(ep) = endpoints
        .iter()
        .find(|e| e.flow == "render" && e.state == "active" && e.is_target && !e.is_handsfree)
    {
        return Some((ep.id.clone(), ep.name.clone()));
    }
    None
}

/// Returns current Windows default render endpoint (id, name).
pub fn get_default_render_endpoint() -> Option<(String, String)> {
    let _com = ComGuard::init_mta();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let dev = enumerator.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
        let id = get_device_id(&dev);
        let name = get_device_friendly_name(&dev);
        if id.is_empty() {
            None
        } else {
            Some((id, name))
        }
    }
}

/// Enforces AirPods microphone & hands-free disable rules according to `AppConfig`.
pub fn apply_mic_guard(cfg: &AppConfig) -> GuardActionReport {
    let mut report = GuardActionReport::default();
    if !cfg.auto_disable_mic {
        return report;
    }

    let _com = ComGuard::init_mta();
    let endpoints = match enumerate_endpoints(cfg) {
        Ok(eps) => eps,
        Err(e) => {
            report.errors.push(e);
            return report;
        }
    };

    let policy = match PolicyConfig::new() {
        Ok(p) => p,
        Err(e) => {
            report.errors.push(e);
            return report;
        }
    };

    // 1. If default capture device is AirPods, switch to another active non-target mic first!
    if cfg.auto_switch_default_mic {
        let default_is_target = endpoints
            .iter()
            .any(|e| e.flow == "capture" && e.is_default && e.is_target);
        if default_is_target {
            if let Some(fallback) = endpoints
                .iter()
                .find(|e| e.flow == "capture" && e.state == "active" && !e.is_target)
            {
                if policy.set_default_endpoint_all_roles(&fallback.id).is_ok() {
                    report.switched_default_mic_to = Some(fallback.name.clone());
                }
            }
        }
    }

    // 2. Disable matching Capture endpoints and (optionally) Hands-Free Render endpoints
    let enumerator: Option<IMMDeviceEnumerator> =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok() };

    for ep in &endpoints {
        let should_disable_capture = ep.flow == "capture" && ep.is_target;
        let should_disable_hf_render =
            cfg.disable_handsfree_render && ep.flow == "render" && ep.is_target && ep.is_handsfree;

        if !(should_disable_capture || should_disable_hf_render) {
            continue;
        }
        if ep.state == "disabled" {
            continue;
        }

        match policy.set_endpoint_visibility(&ep.id, false) {
            Ok(()) => {
                let kind = if ep.flow == "capture" { "麦克风" } else { "免提输出" };
                report
                    .disabled_endpoints
                    .push(format!("{} [{}]", ep.name, kind));
            }
            Err(hr) => {
                if is_access_denied(hr) {
                    report.needs_elevation = true;
                    // Fallback: mute active target capture endpoint so at least mic input is silenced
                    if ep.flow == "capture" && ep.state == "active" {
                        if let Some(ref en) = enumerator {
                            let wide: Vec<u16> =
                                ep.id.encode_utf16().chain(std::iter::once(0)).collect();
                            if let Ok(dev) = unsafe { en.GetDevice(PCWSTR(wide.as_ptr())) } {
                                if get_endpoint_mute(&dev) != Some(true)
                                    && set_endpoint_mute(&dev, true).is_ok()
                                {
                                    report.muted_endpoints.push(ep.name.clone());
                                }
                            }
                        }
                    }
                } else {
                    report.errors.push(format!(
                        "禁用 {} 失败 (HRESULT 0x{:08X})",
                        ep.name, hr.0 as u32
                    ));
                }
            }
        }
    }

    report
}

/// Restores (re-enables) all disabled target microphone and Hands-Free endpoints.
pub fn restore_target_endpoints(cfg: &AppConfig) -> GuardActionReport {
    let mut report = GuardActionReport::default();
    let _com = ComGuard::init_mta();

    let endpoints = match enumerate_endpoints(cfg) {
        Ok(eps) => eps,
        Err(e) => {
            report.errors.push(e);
            return report;
        }
    };

    let policy = match PolicyConfig::new() {
        Ok(p) => p,
        Err(e) => {
            report.errors.push(e);
            return report;
        }
    };

    let enumerator: Option<IMMDeviceEnumerator> =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok() };

    for ep in &endpoints {
        let is_target_mic_or_hf =
            (ep.flow == "capture" && ep.is_target) || (ep.flow == "render" && ep.is_target && ep.is_handsfree);
        if !is_target_mic_or_hf {
            continue;
        }
        if ep.state == "disabled" {
            match policy.set_endpoint_visibility(&ep.id, true) {
                Ok(()) => report.restored_endpoints.push(ep.name.clone()),
                Err(hr) => {
                    if is_access_denied(hr) {
                        report.needs_elevation = true;
                    } else {
                        report.errors.push(format!(
                            "恢复 {} 失败 (HRESULT 0x{:08X})",
                            ep.name, hr.0 as u32
                        ));
                    }
                }
            }
        }
        // Unmute if previously muted as fallback
        if ep.flow == "capture" && ep.is_muted == Some(true) {
            if let Some(ref en) = enumerator {
                let wide: Vec<u16> = ep.id.encode_utf16().chain(std::iter::once(0)).collect();
                if let Ok(dev) = unsafe { en.GetDevice(PCWSTR(wide.as_ptr())) } {
                    let _ = set_endpoint_mute(&dev, false);
                }
            }
        }
    }

    report
}

/// Manually enables or disables a single audio endpoint by its Windows device ID.
pub fn set_single_endpoint_enabled(
    device_id: &str,
    enabled: bool,
) -> Result<(), (bool, String)> {
    let _com = ComGuard::init_mta();
    let policy = PolicyConfig::new().map_err(|e| (false, e))?;
    policy.set_endpoint_visibility(device_id, enabled).map_err(|hr| {
        if is_access_denied(hr) {
            (
                true,
                "需要管理员权限才能更改此音频设备的启用/禁用状态".to_string(),
            )
        } else {
            (
                false,
                format!("操作失败 (HRESULT 0x{:08X})", hr.0 as u32),
            )
        }
    })
}

/// Lists applications currently recording from any active capture endpoint (inspired by StereoKeeper).
pub fn list_active_mic_sessions(cfg: &AppConfig) -> Vec<ActiveMicSession> {
    let _com = ComGuard::init_mta();
    let mut sessions = Vec::new();
    unsafe {
        let Ok(enumerator): Result<IMMDeviceEnumerator, _> =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return sessions;
        };
        let Ok(coll) = enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) else {
            return sessions;
        };
        let count = coll.GetCount().unwrap_or(0);
        for i in 0..count {
            let Ok(dev) = coll.Item(i) else { continue };
            let ep_name = get_device_friendly_name(&dev);
            let is_target_mic = cfg.matches_target(&ep_name);
            let Ok(mgr): Result<IAudioSessionManager2, _> = dev.Activate(CLSCTX_ALL, None) else {
                continue;
            };
            let Ok(senum) = mgr.GetSessionEnumerator() else {
                continue;
            };
            let scount = senum.GetCount().unwrap_or(0);
            for j in 0..scount {
                let Ok(ctrl) = senum.GetSession(j) else {
                    continue;
                };
                if ctrl.GetState().ok() != Some(AudioSessionStateActive) {
                    continue;
                }
                let Ok(ctrl2): Result<IAudioSessionControl2, _> = ctrl.cast() else {
                    continue;
                };
                let pid = ctrl2.GetProcessId().unwrap_or(0);
                if pid == 0 {
                    continue;
                }
                let pname = get_process_name(pid).unwrap_or_else(|| format!("PID {pid}"));
                sessions.push(ActiveMicSession {
                    pid,
                    process_name: pname,
                    endpoint_name: ep_name.clone(),
                    is_target_mic,
                });
            }
        }
    }
    sessions
}

fn get_process_name(pid: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; MAX_PATH as usize];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        full.rsplit(['\\', '/']).next().map(|s| s.to_string())
    }
}

#[implement(IMMNotificationClient)]
struct AudioEventNotifier {
    tx: Sender<String>,
}

impl IMMNotificationClient_Impl for AudioEventNotifier_Impl {
    fn OnDeviceStateChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        dwnewstate: DEVICE_STATE,
    ) -> windows_core::Result<()> {
        let _ = self
            .tx
            .send(format!("state_changed:{}", state_to_str(dwnewstate)));
        Ok(())
    }

    fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> windows_core::Result<()> {
        let _ = self.tx.send("device_added".to_string());
        Ok(())
    }

    fn OnDeviceRemoved(&self, _pwstrdeviceid: &PCWSTR) -> windows_core::Result<()> {
        let _ = self.tx.send("device_removed".to_string());
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        _role: ERole,
        _pwstrdefaultdeviceid: &PCWSTR,
    ) -> windows_core::Result<()> {
        let kind = if flow == eCapture { "capture" } else { "render" };
        let _ = self.tx.send(format!("default_changed:{kind}"));
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _key: &PROPERTYKEY,
    ) -> windows_core::Result<()> {
        Ok(())
    }
}

/// Starts a background COM watcher thread listening for real-time audio endpoint events.
pub fn spawn_audio_watcher(tx: Sender<String>, stop: Arc<AtomicBool>) {
    let _ = DEVICE_STATEMASK_ALL; // reference check
    let _ = thread::Builder::new()
        .name("audio-watcher".to_string())
        .spawn(move || {
            let _com = ComGuard::init_mta();
            unsafe {
                let Ok(enumerator): Result<IMMDeviceEnumerator, _> =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                else {
                    return;
                };
                let client: IMMNotificationClient = AudioEventNotifier { tx }.into();
                if enumerator
                    .RegisterEndpointNotificationCallback(&client)
                    .is_err()
                {
                    return;
                }
                while !stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(250));
                }
                let _ = enumerator.UnregisterEndpointNotificationCallback(&client);
            }
        });
}
