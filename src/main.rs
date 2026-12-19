#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio_guard;
mod bluetooth;
mod config;
mod icon;
mod low_latency;
mod policy_config;
mod system_settings;

use audio_guard::{
    apply_mic_guard, enumerate_endpoints, find_target_stereo_render, list_active_mic_sessions,
    restore_target_endpoints, set_single_endpoint_enabled, spawn_audio_watcher, ActiveMicSession,
    AudioEndpointInfo,
};
use bluetooth::{
    apply_target_hfp_state, enumerate_bluetooth_devices, set_device_hfp_enabled, BleAirPodsBattery,
    BleBatteryMonitor, BluetoothDeviceSummary,
};
use config::{AppConfig, EventLog, LogEntry};
use low_latency::{probe_render_capabilities, LowLatencyEngine, LowLatencyStatus};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use system_settings::{
    ducking_label, get_ducking_preference, is_auto_start_enabled, is_elevated,
    open_sound_control_panel, relaunch_as_admin, set_auto_start, set_disable_audio_ducking,
    SingleInstanceGuard,
};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::platform::windows::WindowExtWindows;
use tao::window::{Icon as WindowIcon, WindowBuilder};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon as TrayIconImage, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use wry::WebViewBuilder;

const UI_HTML: &str = include_str!("../ui/index.html");

#[derive(Debug, Clone, Serialize)]
struct AppStateSnapshot {
    config: AppConfig,
    is_elevated: bool,
    needs_elevation: bool,
    ducking_value: u32,
    ducking_label: String,
    low_latency: LowLatencyStatus,
    endpoints: Vec<AudioEndpointInfo>,
    bluetooth_devices: Vec<BluetoothDeviceSummary>,
    active_mic_sessions: Vec<ActiveMicSession>,
    ble_battery: Option<BleAirPodsBattery>,
    logs: Vec<LogEntry>,
}

#[derive(Debug)]
enum UserEvent {
    PushState(AppStateSnapshot),
    Toast(String),
    IpcCommand(String),
    TrayMenu(String),
    TrayToggleWindow,
    ExitApp,
}

#[derive(Debug, Deserialize)]
struct IpcMessage {
    cmd: String,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    value: serde_json::Value,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    address: Option<u64>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    tab: Option<String>,
}

struct SharedBackend {
    config: Mutex<AppConfig>,
    logs: Mutex<EventLog>,
    needs_elevation: AtomicBool,
    low_latency: LowLatencyEngine,
    ble_monitor: BleBatteryMonitor,
}

impl SharedBackend {
    fn log(&self, level: &str, msg: impl Into<String>) {
        if let Ok(mut logs) = self.logs.lock() {
            logs.push(level, msg);
        }
    }

    fn build_snapshot(&self) -> AppStateSnapshot {
        let mut cfg = self.config.lock().map(|c| c.clone()).unwrap_or_default();
        cfg.auto_start = is_auto_start_enabled();
        let endpoints = enumerate_endpoints(&cfg).unwrap_or_default();
        let bluetooth_devices = enumerate_bluetooth_devices(&cfg);
        let active_mic_sessions = list_active_mic_sessions(&cfg);
        let ducking_value = get_ducking_preference();
        let logs = self.logs.lock().map(|l| l.snapshot()).unwrap_or_default();

        AppStateSnapshot {
            config: cfg,
            is_elevated: is_elevated(),
            needs_elevation: self.needs_elevation.load(Ordering::Relaxed),
            ducking_value,
            ducking_label: ducking_label(ducking_value).to_string(),
            low_latency: self.low_latency.status(),
            endpoints,
            bluetooth_devices,
            active_mic_sessions,
            ble_battery: self.ble_monitor.current(),
            logs,
        }
    }

    fn enforce_all(&self, reason: &str) {
        let cfg = self.config.lock().map(|c| c.clone()).unwrap_or_default();

        // 1. Auto-disable AirPods microphone & Hands-Free endpoints
        if cfg.auto_disable_mic {
            let report = apply_mic_guard(&cfg);
            if report.needs_elevation {
                self.needs_elevation.store(true, Ordering::Relaxed);
            }
            for d in &report.disabled_endpoints {
                self.log("ok", format!("[{reason}] 已自动关闭: {d}"));
            }
            if let Some(ref mic) = report.switched_default_mic_to {
                self.log("ok", format!("[{reason}] 默认麦克风已切换至: {mic}"));
            }
            for m in &report.muted_endpoints {
                self.log(
                    "warn",
                    format!("[{reason}] 无管理员权限，已静音回退保护: {m}"),
                );
            }
            for err in &report.errors {
                self.log("err", err.clone());
            }
        }

        // 2. Optional Bluetooth HFP deep disable
        if cfg.auto_disable_bt_hfp {
            let (changed, elev, errs) = apply_target_hfp_state(&cfg, false);
            if elev {
                self.needs_elevation.store(true, Ordering::Relaxed);
            }
            for dev in changed {
                self.log("ok", format!("[{reason}] 已关闭蓝牙 HFP 免提服务: {dev}"));
            }
            for err in errs {
                self.log("err", err);
            }
        }

        // 3. Windows Communications Auto-Ducking protection
        if cfg.disable_audio_ducking && get_ducking_preference() != 3 {
            match set_disable_audio_ducking(true) {
                Ok(()) => self.log("ok", "已关闭 Windows 通话自动降音 (UserDuckingPreference=3)"),
                Err(e) => self.log("err", e),
            }
        }

        // 4. Refresh low-latency stream target
        self.low_latency.update_config(cfg);
    }
}

fn enable_dark_titlebar(hwnd_raw: isize) {
    unsafe {
        let hwnd = HWND(hwnd_raw as *mut _);
        let dark: i32 = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const i32 as *const _,
            std::mem::size_of::<i32>() as u32,
        );
    }
}

/// CLI diagnostic probe (`AirPodsGuard.exe --probe`) for verifying APIs without altering system state.
fn run_probe_cli() {
    let cfg = AppConfig::load();
    println!("=== AirPodsGuard 诊断探测 (--probe) ===");
    println!("管理员权限: {}", is_elevated());
    let duck = get_ducking_preference();
    println!("Windows 通话降音策略: {} ({})", duck, ducking_label(duck));

    println!("\n--- 音频端点 ---");
    match enumerate_endpoints(&cfg) {
        Ok(eps) => {
            for ep in &eps {
                println!(
                    "  [{}|{}] {}{}{}{} | id={}",
                    ep.flow,
                    ep.state,
                    ep.name,
                    if ep.is_target { " [TARGET]" } else { "" },
                    if ep.is_handsfree { " [HFP]" } else { "" },
                    if ep.is_default { " [DEFAULT]" } else { "" },
                    ep.id
                );
            }
        }
        Err(e) => println!("  枚举失败: {e}"),
    }

    println!("\n--- AirPods 立体声低延迟能力探测 ---");
    if let Some((id, name)) = find_target_stereo_render(&cfg) {
        match probe_render_capabilities(&id) {
            Ok((sr, def_ms, min_ms, max_ms)) => {
                println!(
                    "  设备: {name}\n  采样率: {sr} Hz | 默认周期: {def_ms:.2} ms | 最小周期: {min_ms:.2} ms | 最大周期: {max_ms:.2} ms"
                );
            }
            Err(e) => println!("  设备: {name} | 探测失败: {e}"),
        }
    } else {
        println!("  当前未检测到处于 Active 状态的 AirPods 立体声播放端点");
    }

    println!("\n--- 已配对蓝牙音频设备 ---");
    for dev in enumerate_bluetooth_devices(&cfg) {
        println!(
            "  {} ({}) | connected={} | target={} | A2DP={} | HFP={}",
            dev.name, dev.address, dev.connected, dev.is_target, dev.has_a2dp, dev.hfp_enabled
        );
    }

    println!("\n--- IPolicyConfig COM & SetEndpointVisibility 测试 ---");
    {
        let _com = audio_guard::ComGuard::init_mta();
        match policy_config::PolicyConfig::new() {
            Ok(pc) => {
                println!("  IPolicyConfig 接口初始化成功!");
                // Non-destructive no-op test: re-apply same disabled state on an already-disabled endpoint
                if let Ok(eps) = enumerate_endpoints(&cfg) {
                    if let Some(ep) = eps.iter().find(|e| e.flow == "capture" && e.is_target && e.state == "disabled") {
                        match pc.set_endpoint_visibility(&ep.id, false) {
                            Ok(()) => println!("  SetEndpointVisibility(无管理员) 调用成功 (S_OK)! 目标: {}", ep.name),
                            Err(hr) => println!("  SetEndpointVisibility 返回 HRESULT 0x{:08X} (is_access_denied={})", hr.0 as u32, policy_config::is_access_denied(hr)),
                        }
                    }
                }
            }
            Err(e) => println!("  IPolicyConfig 初始化失败: {e}"),
        }
    }

    println!("\n--- BLE 电量广播 & 低延迟 WASAPI 引擎短暂试运行 (2秒) ---");
    let mut ble = BleBatteryMonitor::start();
    let mut engine = LowLatencyEngine::start(cfg.clone());
    thread::sleep(Duration::from_millis(2000));
    let st = engine.status();
    println!("  低延迟引擎状态: {:?}", st);
    println!("  BLE 电量检测: {:?}", ble.current());
    engine.stop();
    ble.stop();
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--probe") {
        // Attach console output when invoked from terminal in release windows_subsystem mode
        #[cfg(not(debug_assertions))]
        unsafe {
            use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
        run_probe_cli();
        return;
    }

    let start_minimized = args.iter().any(|a| a == "--minimized");
    let is_elevated_relaunch = args.iter().any(|a| a == "--elevated-relaunch");

    // Single instance protection (skip brief race during UAC relaunch)
    let mut _instance_guard = SingleInstanceGuard::try_acquire();
    if _instance_guard.is_none() && is_elevated_relaunch {
        for _ in 0..15 {
            thread::sleep(Duration::from_millis(150));
            _instance_guard = SingleInstanceGuard::try_acquire();
            if _instance_guard.is_some() {
                break;
            }
        }
    }
    if _instance_guard.is_none() {
        return;
    }

    let mut cfg = AppConfig::load();
    cfg.auto_start = is_auto_start_enabled();

    let low_latency = LowLatencyEngine::start(cfg.clone());
    let ble_monitor = BleBatteryMonitor::start();

    let backend = Arc::new(SharedBackend {
        config: Mutex::new(cfg.clone()),
        logs: Mutex::new(EventLog::default()),
        needs_elevation: AtomicBool::new(false),
        low_latency,
        ble_monitor,
    });

    backend.log(
        "info",
        format!(
            "AirPodsGuard v1.0.0 已启动 ({})",
            if is_elevated() {
                "管理员模式"
            } else {
                "标准用户模式"
            }
        ),
    );
    backend.enforce_all("启动保护");

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy: EventLoopProxy<UserEvent> = event_loop.create_proxy();

    // Window Icon
    let win_rgba = icon::render_airpods_icon_rgba(64, None);
    let win_icon = WindowIcon::from_rgba(win_rgba, 64, 64).ok();

    let window = WindowBuilder::new()
        .with_title("AirPodsGuard — AirPods 防调音与音频低延迟")
        .with_inner_size(LogicalSize::new(980.0, 670.0))
        .with_min_inner_size(LogicalSize::new(820.0, 540.0))
        .with_window_icon(win_icon)
        .with_visible(!start_minimized && !cfg.start_minimized)
        .build(&event_loop)
        .expect("Failed to create window");

    enable_dark_titlebar(window.hwnd());

    // Build WebView2
    let ipc_proxy = proxy.clone();
    let webview = WebViewBuilder::new()
        .with_html(UI_HTML)
        .with_ipc_handler(move |req| {
            let _ = ipc_proxy.send_event(UserEvent::IpcCommand(req.body().to_string()));
        })
        .build(&window)
        .expect("Failed to initialize Edge WebView2");

    // System Tray Menu
    let tray_menu = Menu::new();
    let item_open = MenuItem::with_id("open", "打开 AirPodsGuard 主界面", true, None);
    let item_mic_guard = CheckMenuItem::with_id(
        "toggle_mic",
        "自动关闭 AirPods 麦克风 (防调音)",
        true,
        cfg.auto_disable_mic,
        None,
    );
    let item_low_lat = CheckMenuItem::with_id(
        "toggle_latency",
        "音频低延迟模式 (WASAPI 保活)",
        true,
        cfg.low_audio_latency,
        None,
    );
    let item_restore = MenuItem::with_id("restore_mics", "立即恢复 AirPods 麦克风", true, None);
    let item_exit = MenuItem::with_id("exit", "退出 AirPodsGuard", true, None);

    let _ = tray_menu.append_items(&[
        &item_open,
        &PredefinedMenuItem::separator(),
        &item_mic_guard,
        &item_low_lat,
        &item_restore,
        &PredefinedMenuItem::separator(),
        &item_exit,
    ]);

    let tray_rgba = icon::render_airpods_icon_rgba(32, Some((48, 209, 88)));
    let tray_icon_img = TrayIconImage::from_rgba(tray_rgba, 32, 32).expect("tray icon");
    let _tray = TrayIconBuilder::new()
        .with_menu(Box::new(tray_menu))
        .with_tooltip("AirPodsGuard — 麦克风防调音 & 音频低延迟")
        .with_icon(tray_icon_img)
        .build()
        .expect("Failed to build tray icon");

    // Tray event bridge thread
    let stop_flag = Arc::new(AtomicBool::new(false));
    {
        let proxy_t = proxy.clone();
        let stop_t = Arc::clone(&stop_flag);
        thread::spawn(move || {
            let menu_rx = MenuEvent::receiver();
            let tray_rx = TrayIconEvent::receiver();
            while !stop_t.load(Ordering::Relaxed) {
                while let Ok(ev) = menu_rx.try_recv() {
                    let _ = proxy_t.send_event(UserEvent::TrayMenu(ev.id.0));
                }
                while let Ok(ev) = tray_rx.try_recv() {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = ev
                    {
                        let _ = proxy_t.send_event(UserEvent::TrayToggleWindow);
                    }
                }
                thread::sleep(Duration::from_millis(60));
            }
        });
    }

    // Core Audio IMMNotificationClient + Periodic refresh thread
    let (audio_ev_tx, audio_ev_rx) = mpsc::channel::<String>();
    spawn_audio_watcher(audio_ev_tx, Arc::clone(&stop_flag));

    {
        let backend_bg = Arc::clone(&backend);
        let proxy_bg = proxy.clone();
        let stop_bg = Arc::clone(&stop_flag);
        thread::spawn(move || {
            let mut last_poll = Instant::now();
            while !stop_bg.load(Ordering::Relaxed) {
                let mut triggered_reason: Option<String> = None;
                if let Ok(ev) = audio_ev_rx.recv_timeout(Duration::from_millis(300)) {
                    // Drain burst of notifications from a single Bluetooth connect/disconnect event
                    thread::sleep(Duration::from_millis(250));
                    while audio_ev_rx.try_recv().is_ok() {}
                    triggered_reason = Some(format!("音频变更({ev})"));
                }

                if let Some(reason) = triggered_reason {
                    backend_bg.enforce_all(&reason);
                    backend_bg.low_latency.trigger_rebind();
                    let snap = backend_bg.build_snapshot();
                    let _ = proxy_bg.send_event(UserEvent::PushState(snap));
                    last_poll = Instant::now();
                } else if last_poll.elapsed() >= Duration::from_secs(3) {
                    let snap = backend_bg.build_snapshot();
                    let _ = proxy_bg.send_event(UserEvent::PushState(snap));
                    last_poll = Instant::now();
                }
            }
        });
    }

    let backend_loop = Arc::clone(&backend);
    let proxy_loop = proxy.clone();
    let stop_loop = Arc::clone(&stop_flag);

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                let close_to_tray = backend_loop
                    .config
                    .lock()
                    .map(|c| c.close_to_tray)
                    .unwrap_or(true);
                if close_to_tray {
                    window.set_visible(false);
                } else {
                    stop_loop.store(true, Ordering::SeqCst);
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::UserEvent(user_ev) => match user_ev {
                UserEvent::PushState(snap) => {
                    item_mic_guard.set_checked(snap.config.auto_disable_mic);
                    item_low_lat.set_checked(snap.config.low_audio_latency);
                    if let Ok(json) = serde_json::to_string(&snap) {
                        let script = format!("window.__receiveState && window.__receiveState({json});");
                        let _ = webview.evaluate_script(&script);
                    }
                }
                UserEvent::Toast(msg) => {
                    if let Ok(j) = serde_json::to_string(&msg) {
                        let _ = webview.evaluate_script(&format!("window.__notify && window.__notify({j});"));
                    }
                }
                UserEvent::TrayToggleWindow => {
                    if window.is_visible() {
                        window.set_visible(false);
                    } else {
                        window.set_visible(true);
                        window.set_minimized(false);
                        window.set_focus();
                        let snap = backend_loop.build_snapshot();
                        let _ = proxy_loop.send_event(UserEvent::PushState(snap));
                    }
                }
                UserEvent::TrayMenu(id) => match id.as_str() {
                    "open" => {
                        window.set_visible(true);
                        window.set_minimized(false);
                        window.set_focus();
                        let snap = backend_loop.build_snapshot();
                        let _ = proxy_loop.send_event(UserEvent::PushState(snap));
                    }
                    "toggle_mic" => {
                        let b = Arc::clone(&backend_loop);
                        let p = proxy_loop.clone();
                        thread::spawn(move || {
                            let new_val = {
                                let mut cfg = b.config.lock().unwrap();
                                cfg.auto_disable_mic = !cfg.auto_disable_mic;
                                let _ = cfg.save();
                                cfg.auto_disable_mic
                            };
                            b.log(
                                "info",
                                format!(
                                    "托盘切换：自动关闭 AirPods 麦克风 -> {}",
                                    if new_val { "开启" } else { "关闭" }
                                ),
                            );
                            if new_val {
                                b.enforce_all("托盘开启");
                            }
                            let _ = p.send_event(UserEvent::PushState(b.build_snapshot()));
                        });
                    }
                    "toggle_latency" => {
                        let b = Arc::clone(&backend_loop);
                        let p = proxy_loop.clone();
                        thread::spawn(move || {
                            let cfg_clone = {
                                let mut cfg = b.config.lock().unwrap();
                                cfg.low_audio_latency = !cfg.low_audio_latency;
                                let _ = cfg.save();
                                cfg.clone()
                            };
                            b.log(
                                "info",
                                format!(
                                    "托盘切换：音频低延迟模式 -> {}",
                                    if cfg_clone.low_audio_latency {
                                        "开启"
                                    } else {
                                        "关闭"
                                    }
                                ),
                            );
                            b.low_latency.update_config(cfg_clone);
                            thread::sleep(Duration::from_millis(250));
                            let _ = p.send_event(UserEvent::PushState(b.build_snapshot()));
                        });
                    }
                    "restore_mics" => {
                        let b = Arc::clone(&backend_loop);
                        let p = proxy_loop.clone();
                        thread::spawn(move || {
                            handle_restore_mics(&b, &p);
                        });
                    }
                    "exit" => {
                        stop_loop.store(true, Ordering::SeqCst);
                        *control_flow = ControlFlow::Exit;
                    }
                    _ => {}
                },
                UserEvent::IpcCommand(raw) => {
                    let b = Arc::clone(&backend_loop);
                    let p = proxy_loop.clone();
                    thread::spawn(move || {
                        handle_ipc_command(&raw, &b, &p);
                    });
                }
                UserEvent::ExitApp => {
                    stop_loop.store(true, Ordering::SeqCst);
                    *control_flow = ControlFlow::Exit;
                }
            },
            _ => {}
        }
    });
}

fn handle_restore_mics(backend: &Arc<SharedBackend>, proxy: &EventLoopProxy<UserEvent>) {
    let cfg = {
        let mut c = backend.config.lock().unwrap();
        c.auto_disable_mic = false;
        c.auto_disable_bt_hfp = false;
        let _ = c.save();
        c.clone()
    };
    let report = restore_target_endpoints(&cfg);
    if report.needs_elevation {
        backend.needs_elevation.store(true, Ordering::Relaxed);
    }
    let (hfp_restored, elev2, errs2) = apply_target_hfp_state(&cfg, true);
    if elev2 {
        backend.needs_elevation.store(true, Ordering::Relaxed);
    }
    for ep in &report.restored_endpoints {
        backend.log("ok", format!("已恢复音频端点: {ep}"));
    }
    for d in &hfp_restored {
        backend.log("ok", format!("已恢复蓝牙 HFP 服务: {d}"));
    }
    for e in report.errors.into_iter().chain(errs2) {
        backend.log("err", e);
    }

    let toast = if report.needs_elevation || elev2 {
        "已关闭自动拦截；部分系统端点需管理员权限才能重新启用".to_string()
    } else {
        "已暂停自动拦截并恢复 AirPods 麦克风".to_string()
    };
    let _ = proxy.send_event(UserEvent::Toast(toast));
    let _ = proxy.send_event(UserEvent::PushState(backend.build_snapshot()));
}

fn handle_ipc_command(
    raw: &str,
    backend: &Arc<SharedBackend>,
    proxy: &EventLoopProxy<UserEvent>,
) {
    let Ok(msg) = serde_json::from_str::<IpcMessage>(raw) else {
        return;
    };

    match msg.cmd.as_str() {
        "refresh" => {
            let _ = proxy.send_event(UserEvent::PushState(backend.build_snapshot()));
        }
        "apply_now" => {
            backend.enforce_all("手动刷新");
            let _ = proxy.send_event(UserEvent::Toast("已执行一次完整保护与低延迟同步".into()));
            let _ = proxy.send_event(UserEvent::PushState(backend.build_snapshot()));
        }
        "restore_mics" => {
            handle_restore_mics(backend, proxy);
        }
        "relaunch_admin" => {
            match relaunch_as_admin() {
                Ok(()) => {
                    let _ = proxy.send_event(UserEvent::ExitApp);
                }
                Err(e) => {
                    backend.log("warn", e.clone());
                    let _ = proxy.send_event(UserEvent::Toast(e));
                }
            }
        }
        "open_sound_panel" => {
            open_sound_control_panel(msg.tab.as_deref().unwrap_or("recording"));
        }
        "set_endpoint" => {
            if let (Some(id), Some(en)) = (msg.id, msg.enabled) {
                match set_single_endpoint_enabled(&id, en) {
                    Ok(()) => {
                        backend.log(
                            "ok",
                            format!("已手动{}音频端点", if en { "启用" } else { "禁用" }),
                        );
                        let _ = proxy.send_event(UserEvent::Toast(if en {
                            "已启用该音频设备".into()
                        } else {
                            "已禁用该音频设备".into()
                        }));
                    }
                    Err((elev, err)) => {
                        if elev {
                            backend.needs_elevation.store(true, Ordering::Relaxed);
                        }
                        backend.log("err", err.clone());
                        let _ = proxy.send_event(UserEvent::Toast(err));
                    }
                }
                let _ = proxy.send_event(UserEvent::PushState(backend.build_snapshot()));
            }
        }
        "set_bt_hfp" => {
            if let (Some(addr), Some(en)) = (msg.address, msg.enabled) {
                let name = msg.name.unwrap_or_else(|| "蓝牙设备".into());
                match set_device_hfp_enabled(addr, en) {
                    Ok(()) => {
                        backend.log(
                            "ok",
                            format!(
                                "已{} {} 的蓝牙 HFP 免提协议",
                                if en { "恢复" } else { "禁用" },
                                name
                            ),
                        );
                        let _ = proxy.send_event(UserEvent::Toast(format!(
                            "已{} {} 的免提协议",
                            if en { "恢复" } else { "禁用" },
                            name
                        )));
                    }
                    Err((elev, err)) => {
                        if elev {
                            backend.needs_elevation.store(true, Ordering::Relaxed);
                        }
                        backend.log("err", err.clone());
                        let _ = proxy.send_event(UserEvent::Toast(err));
                    }
                }
                let _ = proxy.send_event(UserEvent::PushState(backend.build_snapshot()));
            }
        }
        "reset_defaults" => {
            let def = AppConfig::default();
            let _ = def.save();
            *backend.config.lock().unwrap() = def;
            backend.log("info", "已恢复默认设置");
            backend.enforce_all("恢复默认");
            let _ = proxy.send_event(UserEvent::Toast("已恢复默认设置".into()));
            let _ = proxy.send_event(UserEvent::PushState(backend.build_snapshot()));
        }
        "update_config" => {
            let Some(key) = msg.key else { return };
            let mut should_enforce = false;
            let mut should_update_ll = false;
            let mut toast_msg: Option<String> = None;

            {
                let mut cfg = backend.config.lock().unwrap();
                match key.as_str() {
                    "auto_disable_mic" => {
                        if let Some(v) = msg.value.as_bool() {
                            cfg.auto_disable_mic = v;
                            should_enforce = v;
                            toast_msg = Some(if v {
                                "已开启自动关闭 AirPods 麦克风".into()
                            } else {
                                "已暂停自动关闭麦克风（如需立即启用请点击「恢复麦克风」）".into()
                            });
                        }
                    }
                    "disable_handsfree_render" => {
                        if let Some(v) = msg.value.as_bool() {
                            cfg.disable_handsfree_render = v;
                            should_enforce = true;
                        }
                    }
                    "auto_switch_default_mic" => {
                        if let Some(v) = msg.value.as_bool() {
                            cfg.auto_switch_default_mic = v;
                            should_enforce = true;
                        }
                    }
                    "auto_disable_bt_hfp" => {
                        if let Some(v) = msg.value.as_bool() {
                            cfg.auto_disable_bt_hfp = v;
                            should_enforce = true;
                        }
                    }
                    "low_audio_latency" => {
                        if let Some(v) = msg.value.as_bool() {
                            cfg.low_audio_latency = v;
                            should_update_ll = true;
                            toast_msg = Some(if v {
                                "已开启音频低延迟模式".into()
                            } else {
                                "已关闭音频低延迟模式".into()
                            });
                        }
                    }
                    "low_latency_scope" => {
                        if let Some(v) = msg.value.as_str() {
                            cfg.low_latency_scope = v.to_string();
                            should_update_ll = true;
                        }
                    }
                    "disable_audio_ducking" => {
                        if let Some(v) = msg.value.as_bool() {
                            cfg.disable_audio_ducking = v;
                            match set_disable_audio_ducking(v) {
                                Ok(()) => {
                                    backend.log(
                                        "ok",
                                        if v {
                                            "已禁止 Windows 通话自动降音"
                                        } else {
                                            "已恢复 Windows 默认通话降音设置"
                                        },
                                    );
                                }
                                Err(e) => backend.log("err", e),
                            }
                        }
                    }
                    "auto_start" => {
                        if let Some(v) = msg.value.as_bool() {
                            match set_auto_start(v) {
                                Ok(()) => {
                                    cfg.auto_start = v;
                                    toast_msg = Some(if v {
                                        "已开启开机自启动".into()
                                    } else {
                                        "已取消开机自启动".into()
                                    });
                                }
                                Err(e) => {
                                    backend.log("err", e.clone());
                                    toast_msg = Some(e);
                                }
                            }
                        }
                    }
                    "close_to_tray" => {
                        if let Some(v) = msg.value.as_bool() {
                            cfg.close_to_tray = v;
                        }
                    }
                    "start_minimized" => {
                        if let Some(v) = msg.value.as_bool() {
                            cfg.start_minimized = v;
                        }
                    }
                    "target_keywords" => {
                        if let Some(arr) = msg.value.as_array() {
                            let kws: Vec<String> = arr
                                .iter()
                                .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                                .filter(|s| !s.is_empty())
                                .collect();
                            if !kws.is_empty() {
                                cfg.target_keywords = kws;
                                should_enforce = true;
                                should_update_ll = true;
                            }
                        }
                    }
                    _ => {}
                }
                let _ = cfg.save();
            }

            if should_enforce {
                backend.enforce_all("配置变更");
            } else if should_update_ll {
                let cfg_clone = backend.config.lock().unwrap().clone();
                backend.low_latency.update_config(cfg_clone);
                thread::sleep(Duration::from_millis(250));
            }

            if let Some(t) = toast_msg {
                let _ = proxy.send_event(UserEvent::Toast(t));
            }
            let _ = proxy.send_event(UserEvent::PushState(backend.build_snapshot()));
        }
        _ => {}
    }
}
