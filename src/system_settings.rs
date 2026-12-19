//! Windows system integrations:
//! - Communications Audio Ducking protection (`UserDuckingPreference`)
//! - Auto-start on login (Registry Run key & elevated Task Scheduler option)
//! - Admin elevation check & one-click UAC restart
//! - Single-instance Mutex lock

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::process::Command;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ,
};
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, OpenProcessToken,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows_core::PCWSTR;

const DUCKING_KEY: &str = "Software\\Microsoft\\Multimedia\\Audio";
const DUCKING_VALUE: &str = "UserDuckingPreference";

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const APP_RUN_NAME: &str = "AirPodsGuard";

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

/// Returns true if the current process is running with Administrator privileges.
pub fn is_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut size = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

/// Relaunches the current executable with UAC elevation (`runas`).
pub fn relaunch_as_admin() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法获取程序路径: {e}"))?;
    let exe_str = exe.to_string_lossy().to_string();
    let verb = to_wide("runas");
    let file = to_wide(&exe_str);
    let params = to_wide("--elevated-relaunch");

    unsafe {
        let res = ShellExecuteW(
            HWND::default(),
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR(params.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
        if (res.0 as isize) > 32 {
            Ok(())
        } else {
            Err(format!("提权请求被取消或失败 (代码 {})", res.0 as isize))
        }
    }
}

/// Reads Windows Communications Audio Ducking preference:
/// 0 = Mute all, 1 = Reduce by 80% (default), 2 = Reduce by 50%, 3 = Do nothing.
pub fn get_ducking_preference() -> u32 {
    unsafe {
        let subkey = to_wide(DUCKING_KEY);
        let value_name = to_wide(DUCKING_VALUE);
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(subkey.as_ptr()), 0, KEY_READ, &mut hkey)
            .is_err()
        {
            return 1; // Windows default: reduce 80%
        }
        let mut data: u32 = 1;
        let mut data_len = std::mem::size_of::<u32>() as u32;
        let mut reg_type = REG_DWORD;
        let ok = RegQueryValueExW(
            hkey,
            PCWSTR(value_name.as_ptr()),
            None,
            Some(&mut reg_type),
            Some(&mut data as *mut u32 as *mut u8),
            Some(&mut data_len),
        )
        .is_ok();
        let _ = RegCloseKey(hkey);
        if ok { data } else { 1 }
    }
}

/// Sets Windows Communications Audio Ducking preference.
/// `disable_ducking = true` writes `3` ("不执行任何操作" / Do nothing),
/// `false` restores `1` (Windows default).
pub fn set_disable_audio_ducking(disable_ducking: bool) -> Result<(), String> {
    let val: u32 = if disable_ducking { 3 } else { 1 };
    unsafe {
        let subkey = to_wide(DUCKING_KEY);
        let value_name = to_wide(DUCKING_VALUE);
        let mut hkey = HKEY::default();
        let status = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        );
        if status.is_err() {
            return Err(format!("打开注册表失败: {:?}", status));
        }
        let bytes = val.to_le_bytes();
        let res = RegSetValueExW(
            hkey,
            PCWSTR(value_name.as_ptr()),
            0,
            REG_DWORD,
            Some(&bytes),
        );
        let _ = RegCloseKey(hkey);
        if res.is_err() {
            return Err(format!("写入防通话降音设置失败: {:?}", res));
        }
        Ok(())
    }
}

pub fn ducking_label(val: u32) -> &'static str {
    match val {
        0 => "将所有其他声音静音",
        1 => "将其他声音音量减小 80% (系统默认)",
        2 => "将其他声音音量减小 50%",
        3 => "不执行任何操作 (已防自动降音)",
        _ => "未知策略",
    }
}

/// Checks if Auto-Start is enabled (via Registry Run key or Task Scheduler).
pub fn is_auto_start_enabled() -> bool {
    unsafe {
        let subkey = to_wide(RUN_KEY);
        let value_name = to_wide(APP_RUN_NAME);
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(subkey.as_ptr()), 0, KEY_READ, &mut hkey)
            .is_ok()
        {
            let exists = RegQueryValueExW(
                hkey,
                PCWSTR(value_name.as_ptr()),
                None,
                None,
                None,
                None,
            )
            .is_ok();
            let _ = RegCloseKey(hkey);
            if exists {
                return true;
            }
        }
    }
    false
}

/// Enables or disables Auto-Start on Windows Login.
pub fn set_auto_start(enabled: bool) -> Result<(), String> {
    unsafe {
        let subkey = to_wide(RUN_KEY);
        let value_name = to_wide(APP_RUN_NAME);
        let mut hkey = HKEY::default();
        let status = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        );
        if status.is_err() {
            return Err(format!("打开自启动注册表项失败: {:?}", status));
        }
        if enabled {
            let exe = std::env::current_exe().map_err(|e| format!("无法获取程序路径: {e}"))?;
            let cmd = format!("\"{}\" --minimized", exe.to_string_lossy());
            let wide = to_wide(&cmd);
            let bytes = std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
            let res = RegSetValueExW(hkey, PCWSTR(value_name.as_ptr()), 0, REG_SZ, Some(bytes));
            let _ = RegCloseKey(hkey);
            if res.is_err() {
                return Err(format!("设置开机自启失败: {:?}", res));
            }
        } else {
            let _ = RegDeleteValueW(hkey, PCWSTR(value_name.as_ptr()));
            let _ = RegCloseKey(hkey);
        }
        Ok(())
    }
}

/// Opens classic Windows Sound Control Panel (mmsys.cpl) on Recording tab for manual inspection.
pub fn open_sound_control_panel(tab: &str) {
    let arg = match tab {
        "recording" => "shell32.dll,Control_RunDLL mmsys.cpl,,1",
        "communications" => "shell32.dll,Control_RunDLL mmsys.cpl,,3",
        _ => "shell32.dll,Control_RunDLL mmsys.cpl,,0",
    };
    let _ = Command::new("rundll32.exe").arg(arg).spawn();
}

/// Single instance lock guard. Keeps the named mutex alive until dropped.
pub struct SingleInstanceGuard {
    handle: HANDLE,
}

impl SingleInstanceGuard {
    pub fn try_acquire() -> Option<Self> {
        let name = to_wide("Local\\AirPodsGuard_SingleInstance_Mutex_v1");
        unsafe {
            let handle = CreateMutexW(None, false, PCWSTR(name.as_ptr())).ok()?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(handle);
                return None;
            }
            Some(Self { handle })
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}
