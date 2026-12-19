//! Windows Bluetooth device enumeration, HFP (Hands-Free Telephony) service control
//! (`BluetoothSetServiceState`), and Apple Continuity BLE battery scanner
//! (inspired by `SpriteOvO/AirPodsDesktop` and `t4t5/podpower`).

use crate::config::AppConfig;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Devices::Bluetooth::Advertisement::{
    BluetoothLEAdvertisementReceivedEventArgs, BluetoothLEAdvertisementWatcher,
    BluetoothLEScanningMode,
};
use windows::Foundation::TypedEventHandler;
use windows::Storage::Streams::DataReader;
use windows::Win32::Devices::Bluetooth::{
    BluetoothEnumerateInstalledServices, BluetoothFindDeviceClose, BluetoothFindFirstDevice,
    BluetoothFindNextDevice, BluetoothSetServiceState, BLUETOOTH_DEVICE_INFO,
    BLUETOOTH_DEVICE_SEARCH_PARAMS, BLUETOOTH_SERVICE_DISABLE, BLUETOOTH_SERVICE_ENABLE,
};
use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SUCCESS, HANDLE};
use windows_core::GUID;

/// HandsfreeServiceClass_UUID = {0000111E-0000-1000-8000-00805F9B34FB}
pub const HANDSFREE_SERVICE_UUID: GUID = GUID::from_u128(0x0000111e_0000_1000_8000_00805f9b34fb);
/// HeadsetServiceClass_UUID = {00001108-0000-1000-8000-00805F9B34FB}
pub const HEADSET_SERVICE_UUID: GUID = GUID::from_u128(0x00001108_0000_1000_8000_00805f9b34fb);
/// AudioSinkServiceClass_UUID (A2DP Stereo) = {0000110B-0000-1000-8000-00805F9B34FB}
pub const AUDIO_SINK_SERVICE_UUID: GUID = GUID::from_u128(0x0000110b_0000_1000_8000_00805f9b34fb);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BluetoothDeviceSummary {
    pub name: String,
    pub address: String,
    pub address_u64: u64,
    pub connected: bool,
    pub is_target: bool,
    pub has_a2dp: bool,
    pub hfp_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BleAirPodsBattery {
    pub model: String,
    pub is_headset_single: bool,
    pub left: Option<u8>,
    pub right: Option<u8>,
    pub case_bat: Option<u8>,
    pub left_charging: bool,
    pub right_charging: bool,
    pub case_charging: bool,
    pub rssi: i16,
    pub age_secs: u64,
}

#[derive(Debug, Clone)]
struct BleBatteryRecord {
    info: BleAirPodsBattery,
    updated_at: Instant,
}

fn format_bt_address(addr: u64) -> String {
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        (addr >> 40) & 0xFF,
        (addr >> 32) & 0xFF,
        (addr >> 24) & 0xFF,
        (addr >> 16) & 0xFF,
        (addr >> 8) & 0xFF,
        addr & 0xFF,
    )
}

fn wide_buf_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn query_installed_services(dev: &BLUETOOTH_DEVICE_INFO) -> Vec<GUID> {
    unsafe {
        let mut count = 32u32;
        let mut guids = vec![GUID::zeroed(); count as usize];
        let res = BluetoothEnumerateInstalledServices(
            HANDLE::default(),
            dev,
            &mut count,
            Some(guids.as_mut_ptr()),
        );
        if res == ERROR_SUCCESS.0 {
            guids.truncate(count as usize);
            guids
        } else {
            Vec::new()
        }
    }
}

/// Enumerates paired Windows Bluetooth devices and checks A2DP / HFP installed services.
pub fn enumerate_bluetooth_devices(cfg: &AppConfig) -> Vec<BluetoothDeviceSummary> {
    let mut devices = Vec::new();
    unsafe {
        let params = BLUETOOTH_DEVICE_SEARCH_PARAMS {
            dwSize: std::mem::size_of::<BLUETOOTH_DEVICE_SEARCH_PARAMS>() as u32,
            fReturnAuthenticated: true.into(),
            fReturnRemembered: true.into(),
            fReturnUnknown: false.into(),
            fReturnConnected: true.into(),
            fIssueInquiry: false.into(),
            cTimeoutMultiplier: 0,
            hRadio: HANDLE::default(),
        };

        let mut info = BLUETOOTH_DEVICE_INFO {
            dwSize: std::mem::size_of::<BLUETOOTH_DEVICE_INFO>() as u32,
            ..Default::default()
        };

        let Ok(hfind) = BluetoothFindFirstDevice(&params, &mut info) else {
            return devices;
        };

        loop {
            let name = wide_buf_to_string(&info.szName);
            let addr_u64 = info.Address.Anonymous.ullLong;
            let connected = info.fConnected.as_bool();
            let services = query_installed_services(&info);
            let has_a2dp = services.contains(&AUDIO_SINK_SERVICE_UUID);
            let hfp_enabled = services.contains(&HANDSFREE_SERVICE_UUID)
                || services.contains(&HEADSET_SERVICE_UUID);
            let is_target = cfg.matches_target(&name);

            if is_target || has_a2dp || hfp_enabled {
                devices.push(BluetoothDeviceSummary {
                    name,
                    address: format_bt_address(addr_u64),
                    address_u64: addr_u64,
                    connected,
                    is_target,
                    has_a2dp,
                    hfp_enabled,
                });
            }

            info = BLUETOOTH_DEVICE_INFO {
                dwSize: std::mem::size_of::<BLUETOOTH_DEVICE_INFO>() as u32,
                ..Default::default()
            };
            if BluetoothFindNextDevice(hfind, &mut info).is_err() {
                break;
            }
        }

        let _ = BluetoothFindDeviceClose(hfind);
    }

    devices.sort_by(|a, b| {
        b.is_target
            .cmp(&a.is_target)
            .then_with(|| b.connected.cmp(&a.connected))
            .then_with(|| a.name.cmp(&b.name))
    });
    devices
}

/// Enables or disables Bluetooth Hands-Free Telephony (HFP & HSP) service for a paired device.
/// Equivalent to checking/unchecking "Handsfree Telephony" in Devices and Printers -> Properties -> Services.
pub fn set_device_hfp_enabled(address_u64: u64, enabled: bool) -> Result<(), (bool, String)> {
    unsafe {
        let mut dev = BLUETOOTH_DEVICE_INFO {
            dwSize: std::mem::size_of::<BLUETOOTH_DEVICE_INFO>() as u32,
            ..Default::default()
        };
        dev.Address.Anonymous.ullLong = address_u64;

        let flag = if enabled {
            BLUETOOTH_SERVICE_ENABLE
        } else {
            BLUETOOTH_SERVICE_DISABLE
        };

        let res_hfp = BluetoothSetServiceState(
            HANDLE::default(),
            &dev,
            &HANDSFREE_SERVICE_UUID,
            flag,
        );
        // Also attempt Headset service (ignore ERROR_SERVICE_DOES_NOT_EXIST = 1060)
        let _res_hsp = BluetoothSetServiceState(
            HANDLE::default(),
            &dev,
            &HEADSET_SERVICE_UUID,
            flag,
        );

        if res_hfp == ERROR_SUCCESS.0 {
            Ok(())
        } else if res_hfp == ERROR_ACCESS_DENIED.0 {
            Err((
                true,
                "修改蓝牙免提协议 (HFP) 需要管理员权限，请点击右上角提权重启".to_string(),
            ))
        } else if res_hfp == 1060 {
            // ERROR_SERVICE_DOES_NOT_EXIST: already removed / unsupported
            Ok(())
        } else {
            Err((
                false,
                format!("蓝牙 HFP 服务设置失败 (Win32 错误码 {})", res_hfp),
            ))
        }
    }
}

/// Disables or restores HFP service for all matching target Bluetooth devices.
pub fn apply_target_hfp_state(cfg: &AppConfig, enable_hfp: bool) -> (Vec<String>, bool, Vec<String>) {
    let mut changed = Vec::new();
    let mut needs_elevation = false;
    let mut errors = Vec::new();

    for dev in enumerate_bluetooth_devices(cfg) {
        if !dev.is_target {
            continue;
        }
        if dev.hfp_enabled == enable_hfp {
            continue;
        }
        match set_device_hfp_enabled(dev.address_u64, enable_hfp) {
            Ok(()) => changed.push(dev.name),
            Err((elev, msg)) => {
                if elev {
                    needs_elevation = true;
                } else {
                    errors.push(format!("{}: {}", dev.name, msg));
                }
            }
        }
    }
    (changed, needs_elevation, errors)
}

/// Apple Continuity BLE Battery Watcher (passive scanner, zero pairing interference).
pub struct BleBatteryMonitor {
    watcher: Option<BluetoothLEAdvertisementWatcher>,
    latest: Arc<Mutex<Option<BleBatteryRecord>>>,
}

impl BleBatteryMonitor {
    pub fn start() -> Self {
        let latest: Arc<Mutex<Option<BleBatteryRecord>>> = Arc::new(Mutex::new(None));
        let watcher = start_ble_watcher(Arc::clone(&latest)).ok();
        Self { watcher, latest }
    }

    pub fn current(&self) -> Option<BleAirPodsBattery> {
        let guard = self.latest.lock().ok()?;
        let rec = guard.as_ref()?;
        let age = rec.updated_at.elapsed();
        if age > Duration::from_secs(90) {
            return None;
        }
        let mut info = rec.info.clone();
        info.age_secs = age.as_secs();
        Some(info)
    }

    pub fn stop(&mut self) {
        if let Some(w) = self.watcher.take() {
            let _ = w.Stop();
        }
    }
}

impl Drop for BleBatteryMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

fn start_ble_watcher(
    latest: Arc<Mutex<Option<BleBatteryRecord>>>,
) -> windows_core::Result<BluetoothLEAdvertisementWatcher> {
    let watcher = BluetoothLEAdvertisementWatcher::new()?;
    let _ = watcher.SetScanningMode(BluetoothLEScanningMode::Passive);

    let handler = TypedEventHandler::<
        BluetoothLEAdvertisementWatcher,
        BluetoothLEAdvertisementReceivedEventArgs,
    >::new(move |_sender, args| {
        if let Some(args) = args {
            let rssi = args.RawSignalStrengthInDBm().unwrap_or(-100);
            // Ignore very far AirPods packets (likely neighbors)
            if rssi < -82 {
                return Ok(());
            }
            if let Ok(adv) = args.Advertisement() {
                if let Ok(mdata_list) = adv.ManufacturerData() {
                    let count = mdata_list.Size().unwrap_or(0);
                    for i in 0..count {
                        let Ok(item) = mdata_list.GetAt(i) else {
                            continue;
                        };
                        if item.CompanyId().unwrap_or(0) != 0x004C {
                            continue;
                        }
                        let Ok(buf) = item.Data() else { continue };
                        let Ok(reader) = DataReader::FromBuffer(&buf) else {
                            continue;
                        };
                        let len = buf.Length().unwrap_or(0) as usize;
                        if len < 27 {
                            continue;
                        }
                        let mut bytes = vec![0u8; len];
                        if reader.ReadBytes(&mut bytes).is_err() {
                            continue;
                        }
                        if let Some(parsed) = parse_apple_proximity_pairing(&bytes, rssi) {
                            if let Ok(mut guard) = latest.lock() {
                                // Prefer closer device if multiple AirPods nearby
                                let should_replace = match guard.as_ref() {
                                    None => true,
                                    Some(prev) => {
                                        prev.updated_at.elapsed() > Duration::from_secs(15)
                                            || prev.info.model == parsed.model
                                            || parsed.rssi >= prev.info.rssi - 6
                                    }
                                };
                                if should_replace {
                                    *guard = Some(BleBatteryRecord {
                                        info: parsed,
                                        updated_at: Instant::now(),
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    });

    watcher.Received(&handler)?;
    watcher.Start()?;
    Ok(watcher)
}

fn decode_battery_nibble(n: u8) -> Option<u8> {
    match n {
        0..=9 => Some((n * 10 + 5).min(100)),
        10 => Some(100),
        _ => None, // 0xF = unknown / disconnected
    }
}

/// Parses Apple Continuity Proximity Pairing BLE payload (Company ID 0x004C, Type 0x07, Len >= 27).
pub fn parse_apple_proximity_pairing(data: &[u8], rssi: i16) -> Option<BleAirPodsBattery> {
    if data.len() < 27 || data[0] != 0x07 || data[1] < 0x19 {
        return None;
    }
    let model_id = ((data[3] as u16) << 8) | (data[4] as u16);
    let (model, is_headset_single) = match model_id {
        0x0220 => ("AirPods (第 1 代)", false),
        0x0F20 => ("AirPods (第 2 代)", false),
        0x1320 => ("AirPods (第 3 代)", false),
        0x1920 => ("AirPods 4", false),
        0x1B20 => ("AirPods 4 (主动降噪)", false),
        0x0E20 => ("AirPods Pro", false),
        0x1420 => ("AirPods Pro (第 2 代)", false),
        0x2420 => ("AirPods Pro (第 2 代 USB-C)", false),
        0x0A20 => ("AirPods Max", true),
        0x1F20 => ("AirPods Max (USB-C)", true),
        0x0520 => ("BeatsX", true),
        0x0620 => ("Beats Solo3", true),
        0x0920 => ("Beats Studio3", true),
        0x0B20 => ("Powerbeats Pro", false),
        0x0C20 => ("Beats Solo Pro", true),
        0x1120 => ("Beats Studio Buds", false),
        0x1220 => ("Beats Fit Pro", false),
        _ => return None,
    };

    let status = data[5];
    let flipped = (status & 0x20) == 0;

    let pod_a = decode_battery_nibble((data[6] >> 4) & 0x0F);
    let pod_b = decode_battery_nibble(data[6] & 0x0F);
    let case_bat = decode_battery_nibble(data[7] & 0x0F);

    let charge_flags = (data[7] >> 4) & 0x0F;
    let charge_a = (charge_flags & 0x02) != 0;
    let charge_b = (charge_flags & 0x01) != 0;
    let case_charging = (charge_flags & 0x04) != 0;

    let (left, right, left_charging, right_charging) = if is_headset_single {
        let bat = pod_a.or(pod_b);
        let chg = charge_a || charge_b;
        (bat, None, chg, false)
    } else if flipped {
        (pod_b, pod_a, charge_b, charge_a)
    } else {
        (pod_a, pod_b, charge_a, charge_b)
    };

    Some(BleAirPodsBattery {
        model: model.to_string(),
        is_headset_single,
        left,
        right,
        case_bat,
        left_charging,
        right_charging,
        case_charging,
        rssi,
        age_secs: 0,
    })
}
