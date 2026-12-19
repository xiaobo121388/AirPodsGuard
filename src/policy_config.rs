//! Undocumented Windows Core Audio `IPolicyConfig` COM interface wrapper.
//! Used across Windows 10/11 open-source utilities (AudioSwitch, SoundVolumeView, EarTrumpet)
//! to set default audio endpoints and enable/disable (SetEndpointVisibility) audio endpoints.

use std::ffi::c_void;
use windows::Win32::Media::Audio::{eCommunications, eConsole, eMultimedia, ERole};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
use windows_core::{Interface, GUID, HRESULT, PCWSTR};

/// CLSID_CPolicyConfigClient = {870AF99C-171D-4F9E-AF0D-E63DF40C2BC9}
const CLSID_POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

/// IID_IPolicyConfig (Windows 7/8/10/11) = {F8679F50-850A-41CF-9C72-430F290290C8}
const IID_IPOLICY_CONFIG: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);

/// Fallback IID_IPolicyConfigVista = {568B9108-44BF-40B4-9006-86AFE5B5A620}
const IID_IPOLICY_CONFIG_VISTA: GUID = GUID::from_u128(0x568b9108_44bf_40b4_9006_86afe5b5a620);

/// Exact COM vtable layout for `IPolicyConfig` (0-indexed):
///  0: QueryInterface
///  1: AddRef
///  2: Release
///  3: GetMixFormat
///  4: GetDeviceFormat
///  5: ResetDeviceFormat
///  6: SetDeviceFormat
///  7: GetProcessingPeriod
///  8: SetProcessingPeriod
///  9: GetShareMode
/// 10: SetShareMode
/// 11: GetPropertyValue
/// 12: SetPropertyValue
/// 13: SetDefaultEndpoint(PCWSTR wszDeviceId, ERole eRole)
/// 14: SetEndpointVisibility(PCWSTR wszDeviceId, INT bVisible)
#[repr(C)]
struct IPolicyConfigVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    _get_mix_format: *const c_void,
    _get_device_format: *const c_void,
    _reset_device_format: *const c_void,
    _set_device_format: *const c_void,
    _get_processing_period: *const c_void,
    _set_processing_period: *const c_void,
    _get_share_mode: *const c_void,
    _set_share_mode: *const c_void,
    _get_property_value: *const c_void,
    _set_property_value: *const c_void,
    set_default_endpoint: unsafe extern "system" fn(*mut c_void, PCWSTR, ERole) -> HRESULT,
    set_endpoint_visibility: unsafe extern "system" fn(*mut c_void, PCWSTR, i32) -> HRESULT,
}

#[repr(C)]
struct RawPolicyConfig {
    vtbl: *const IPolicyConfigVtbl,
}

pub struct PolicyConfig {
    ptr: *mut RawPolicyConfig,
}

impl PolicyConfig {
    /// Creates a COM instance of `IPolicyConfig`. Caller must have initialized COM on this thread.
    pub fn new() -> Result<Self, String> {
        unsafe {
            let mut raw: *mut c_void = std::ptr::null_mut();
            // CoCreateInstance generic returns IUnknown; query raw interface via CoCreateInstance + QI
            let unknown: windows_core::IUnknown =
                CoCreateInstance(&CLSID_POLICY_CONFIG_CLIENT, None, CLSCTX_ALL)
                    .map_err(|e| format!("创建 CPolicyConfigClient 失败: {e}"))?;

            let vtbl_unk = *(unknown.as_raw() as *const *const IPolicyConfigVtbl);
            let mut hr = ((*vtbl_unk).query_interface)(
                unknown.as_raw(),
                &IID_IPOLICY_CONFIG,
                &mut raw,
            );
            if hr.is_err() || raw.is_null() {
                hr = ((*vtbl_unk).query_interface)(
                    unknown.as_raw(),
                    &IID_IPOLICY_CONFIG_VISTA,
                    &mut raw,
                );
            }
            if hr.is_err() || raw.is_null() {
                return Err(format!(
                    "查询 IPolicyConfig 接口失败: HRESULT 0x{:08X}",
                    hr.0 as u32
                ));
            }
            Ok(Self {
                ptr: raw as *mut RawPolicyConfig,
            })
        }
    }

    /// Enables (`visible = true`) or disables (`visible = false`) an audio endpoint by device ID.
    /// Equivalent to right-clicking the endpoint in Sound Control Panel -> Disable / Enable.
    pub fn set_endpoint_visibility(&self, device_id: &str, visible: bool) -> Result<(), HRESULT> {
        let wide: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let vtbl = &*(*self.ptr).vtbl;
            let hr = (vtbl.set_endpoint_visibility)(
                self.ptr as *mut c_void,
                PCWSTR(wide.as_ptr()),
                if visible { 1 } else { 0 },
            );
            if hr.is_ok() {
                Ok(())
            } else {
                Err(hr)
            }
        }
    }

    /// Sets the default endpoint for Console, Multimedia, and Communications roles.
    pub fn set_default_endpoint_all_roles(&self, device_id: &str) -> Result<(), HRESULT> {
        let wide: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let vtbl = &*(*self.ptr).vtbl;
            for role in [eConsole, eMultimedia, eCommunications] {
                let hr = (vtbl.set_default_endpoint)(
                    self.ptr as *mut c_void,
                    PCWSTR(wide.as_ptr()),
                    role,
                );
                if hr.is_err() {
                    return Err(hr);
                }
            }
            Ok(())
        }
    }
}

impl Drop for PolicyConfig {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                let vtbl = &*(*self.ptr).vtbl;
                (vtbl.release)(self.ptr as *mut c_void);
            }
        }
    }
}

/// Checks if an HRESULT represents E_ACCESSDENIED (0x80070005).
pub fn is_access_denied(hr: HRESULT) -> bool {
    (hr.0 as u32) == 0x8007_0005
}
