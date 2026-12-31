use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::{size_of, zeroed};

use winctl2rust_core::{WinctlError, WinctlResult};
use windows::Win32::Devices::Display::{
    CapabilitiesRequestAndCapabilitiesReply, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, DestroyPhysicalMonitors,
    DisplayConfigGetDeviceInfo, GetCapabilitiesStringLength, GetDisplayConfigBufferSizes,
    GetNumberOfPhysicalMonitorsFromHMONITOR, GetPhysicalMonitorsFromHMONITOR, GetVCPFeatureAndVCPFeatureReply,
    MC_MOMENTARY, MC_VCP_CODE_TYPE, PHYSICAL_MONITOR, QDC_ONLY_ACTIVE_PATHS, QDC_VIRTUAL_MODE_AWARE,
    QueryDisplayConfig, SetVCPFeature,
};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER, ERROR_MORE_DATA,
    ERROR_NO_MORE_ITEMS, ERROR_NOT_FOUND, ERROR_PRIVILEGE_NOT_HELD, ERROR_SUCCESS, HMODULE, LPARAM, POINTL, RECT,
    WIN32_ERROR,
};
use windows::Win32::Graphics::Gdi::{
    CDS_NORESET, CDS_RESET, CDS_SET_PRIMARY, CDS_TEST, CDS_TYPE, CDS_UPDATEREGISTRY, ChangeDisplaySettingsExW,
    DEVMODE_DISPLAY_ORIENTATION, DEVMODEW, DISP_CHANGE, DISP_CHANGE_BADDUALVIEW, DISP_CHANGE_BADFLAGS,
    DISP_CHANGE_BADMODE, DISP_CHANGE_BADPARAM, DISP_CHANGE_FAILED, DISP_CHANGE_NOTUPDATED, DISP_CHANGE_RESTART,
    DISP_CHANGE_SUCCESSFUL, DISPLAY_DEVICE_ACTIVE, DISPLAY_DEVICE_MIRRORING_DRIVER, DISPLAY_DEVICE_PRIMARY_DEVICE,
    DISPLAY_DEVICE_RDPUDD, DISPLAY_DEVICEW, DM_BITSPERPEL, DM_DISPLAYFREQUENCY, DM_DISPLAYORIENTATION, DM_PELSHEIGHT,
    DM_PELSWIDTH, DM_POSITION, DMDO_90, DMDO_180, DMDO_270, DMDO_DEFAULT, ENUM_CURRENT_SETTINGS,
    ENUM_DISPLAY_SETTINGS_FLAGS, EnumDisplayDevicesW, EnumDisplayMonitors, EnumDisplaySettingsExW, GetMonitorInfoW,
    HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_BINARY, REG_VALUE_TYPE, RegCloseKey, RegEnumKeyExW, RegOpenKeyExW,
    RegQueryValueExW,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{EDD_GET_DEVICE_INTERFACE_NAME, MONITORINFOF_PRIMARY};
use windows::core::{BOOL, HSTRING, PCWSTR, PWSTR};

use crate::backend::{
    DdcMonitorSnapshot, DdcSetVcpRequest, DdcSetVcpResult, DdcVcpReading, DisplayBackend, MonitorApplyOp,
    MonitorApplyResult, MonitorConfigEntry, MonitorConfigProfile, MonitorOrientation, MonitorTopologyInfo,
    RawEdidEntry, apply_staged_display_sequence, resolve_monitor_index, topology_to_config_entries,
};
use crate::ddc::{parse_capabilities_string, vcp_code_info};

const DISPLAY_ENUM_ROOT: &str = r"SYSTEM\CurrentControlSet\Enum\DISPLAY";

#[derive(Debug, Default, Clone, Copy)]
pub struct Win32DisplayBackend;

impl Win32DisplayBackend {
    pub fn new() -> Self {
        Self
    }
}

struct OwnedHKey(HKEY);

impl Drop for OwnedHKey {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is an owned registry key handle opened via `RegOpenKeyExW` and closed once on drop.
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

struct OwnedPhysicalMonitors(Vec<PHYSICAL_MONITOR>);

impl Drop for OwnedPhysicalMonitors {
    fn drop(&mut self) {
        if !self.0.is_empty() {
            // SAFETY: `self.0` holds physical monitor handles acquired via `GetPhysicalMonitorsFromHMONITOR`.
            unsafe {
                let _ = DestroyPhysicalMonitors(&self.0);
            }
        }
    }
}

fn map_win32_status(code: u32, context: &str) -> WinctlError {
    if code == ERROR_ACCESS_DENIED.0 || code == ERROR_PRIVILEGE_NOT_HELD.0 {
        return WinctlError::PermissionDenied(format!("{context} (win32 {code})"));
    }
    if code == ERROR_NOT_FOUND.0 || code == ERROR_FILE_NOT_FOUND.0 {
        return WinctlError::HardwareUnavailable(format!("{context} (win32 {code})"));
    }
    if code == ERROR_INVALID_PARAMETER.0 {
        return WinctlError::InvalidInput(format!("{context} (win32 {code})"));
    }
    WinctlError::win32(code, context)
}

fn map_win32_err(err: windows::core::Error, context: &str) -> WinctlError {
    let code = err.code().0 as u32;
    let win32 = code & 0xFFFF;
    if win32 == ERROR_ACCESS_DENIED.0 || win32 == ERROR_PRIVILEGE_NOT_HELD.0 {
        return WinctlError::PermissionDenied(format!("{context}: {}", err.message()));
    }
    if win32 == ERROR_NOT_FOUND.0 || win32 == ERROR_FILE_NOT_FOUND.0 {
        return WinctlError::HardwareUnavailable(format!("{context}: {}", err.message()));
    }
    WinctlError::win32(code, format!("{context}: {}", err.message()))
}

fn map_disp_change(rc: DISP_CHANGE, context: &str) -> WinctlResult<bool> {
    match rc {
        DISP_CHANGE_SUCCESSFUL => Ok(false),
        DISP_CHANGE_RESTART => Ok(true),
        DISP_CHANGE_BADMODE => Err(WinctlError::InvalidInput(format!(
            "{context}: graphics mode not supported (DISP_CHANGE_BADMODE)"
        ))),
        DISP_CHANGE_BADPARAM => Err(WinctlError::InvalidInput(format!(
            "{context}: invalid parameter (DISP_CHANGE_BADPARAM)"
        ))),
        DISP_CHANGE_BADFLAGS => Err(WinctlError::InvalidInput(format!(
            "{context}: invalid flags (DISP_CHANGE_BADFLAGS)"
        ))),
        DISP_CHANGE_NOTUPDATED => Err(WinctlError::PermissionDenied(format!(
            "{context}: unable to write display settings to registry (DISP_CHANGE_NOTUPDATED)"
        ))),
        DISP_CHANGE_BADDUALVIEW => Err(WinctlError::HardwareUnavailable(format!(
            "{context}: system is DualView capable (DISP_CHANGE_BADDUALVIEW)"
        ))),
        DISP_CHANGE_FAILED => Err(WinctlError::win32(
            rc.0 as u32,
            format!("{context}: DISP_CHANGE_FAILED"),
        )),
        other => Err(WinctlError::win32(
            other.0 as u32,
            format!("{context}: DISP_CHANGE({})", other.0),
        )),
    }
}

fn utf16_cstr(slice: &[u16]) -> String {
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    String::from_utf16_lossy(&slice[..end])
}

fn orientation_from_dmdo(raw: DEVMODE_DISPLAY_ORIENTATION) -> MonitorOrientation {
    match raw {
        DMDO_90 => MonitorOrientation::Deg90,
        DMDO_180 => MonitorOrientation::Deg180,
        DMDO_270 => MonitorOrientation::Deg270,
        _ => MonitorOrientation::Deg0,
    }
}

fn dmdo_from_orientation(ori: MonitorOrientation) -> DEVMODE_DISPLAY_ORIENTATION {
    match ori {
        MonitorOrientation::Deg0 => DMDO_DEFAULT,
        MonitorOrientation::Deg90 => DMDO_90,
        MonitorOrientation::Deg180 => DMDO_180,
        MonitorOrientation::Deg270 => DMDO_270,
    }
}

#[derive(Debug, Clone)]
struct CcdTargetMeta {
    friendly_name: String,
    monitor_device_path: String,
}

fn query_ccd_source_to_target() -> HashMap<String, CcdTargetMeta> {
    let mut map = HashMap::new();
    let flags = QDC_ONLY_ACTIVE_PATHS | QDC_VIRTUAL_MODE_AWARE;

    let mut num_paths = 0u32;
    let mut num_modes = 0u32;
    let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> = Vec::new();
    let mut modes: Vec<DISPLAYCONFIG_MODE_INFO> = Vec::new();

    for _ in 0..3 {
        // SAFETY: `num_paths` and `num_modes` are valid stack `u32` out-pointers.
        let st = unsafe { GetDisplayConfigBufferSizes(flags, &raw mut num_paths, &raw mut num_modes) };
        if st != ERROR_SUCCESS || num_paths == 0 {
            return map;
        }
        // SAFETY: `DISPLAYCONFIG_PATH_INFO` is a plain-old-data C struct valid when zeroed.
        let zero_path: DISPLAYCONFIG_PATH_INFO = unsafe { zeroed() };
        paths.resize(num_paths as usize, zero_path);
        // SAFETY: `DISPLAYCONFIG_MODE_INFO` is a plain-old-data C struct valid when zeroed.
        let zero_mode: DISPLAYCONFIG_MODE_INFO = unsafe { zeroed() };
        modes.resize(num_modes as usize, zero_mode);
        // SAFETY: `paths` and `modes` were resized to `num_paths` and `num_modes` elements respectively.
        let qst = unsafe {
            QueryDisplayConfig(
                flags,
                &raw mut num_paths,
                paths.as_mut_ptr(),
                &raw mut num_modes,
                modes.as_mut_ptr(),
                None,
            )
        };
        if qst == ERROR_SUCCESS {
            paths.truncate(num_paths as usize);
            break;
        }
        if qst != ERROR_INSUFFICIENT_BUFFER {
            return map;
        }
    }

    for path in &paths {
        // SAFETY: `DISPLAYCONFIG_SOURCE_DEVICE_NAME` is a plain-old-data C struct valid when zeroed.
        let mut src_name: DISPLAYCONFIG_SOURCE_DEVICE_NAME = unsafe { zeroed() };
        src_name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
        src_name.header.size = u32::try_from(size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>()).unwrap_or(u32::MAX);
        src_name.header.adapterId = path.sourceInfo.adapterId;
        src_name.header.id = path.sourceInfo.id;
        // SAFETY: `src_name.header` specifies exact struct type and byte size of `src_name`.
        let src_rc = unsafe { DisplayConfigGetDeviceInfo(&raw mut src_name.header) };
        if src_rc != ERROR_SUCCESS.0 as i32 {
            continue;
        }
        let gdi_name = utf16_cstr(&src_name.viewGdiDeviceName);
        if gdi_name.is_empty() {
            continue;
        }

        // SAFETY: `DISPLAYCONFIG_TARGET_DEVICE_NAME` is a plain-old-data C struct valid when zeroed.
        let mut tgt_name: DISPLAYCONFIG_TARGET_DEVICE_NAME = unsafe { zeroed() };
        tgt_name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
        tgt_name.header.size = u32::try_from(size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>()).unwrap_or(u32::MAX);
        tgt_name.header.adapterId = path.targetInfo.adapterId;
        tgt_name.header.id = path.targetInfo.id;
        // SAFETY: `tgt_name.header` specifies exact struct type and byte size of `tgt_name`.
        let tgt_rc = unsafe { DisplayConfigGetDeviceInfo(&raw mut tgt_name.header) };
        if tgt_rc != ERROR_SUCCESS.0 as i32 {
            continue;
        }

        let friendly = utf16_cstr(&tgt_name.monitorFriendlyDeviceName);
        let dev_path = utf16_cstr(&tgt_name.monitorDevicePath);
        map.entry(gdi_name).or_insert(CcdTargetMeta {
            friendly_name: friendly,
            monitor_device_path: dev_path,
        });
    }

    map
}

#[derive(Debug, Clone)]
struct EnumMonEntry {
    hmonitor: isize,
    device_name: String,
    primary_hint: bool,
    scale_pct: u32,
}

// SAFETY: GDI `MONITORENUMPROC` callback invoked synchronously by `EnumDisplayMonitors` with `lparam` pointing to `list`.
unsafe extern "system" fn collect_hmonitors_proc(hmon: HMONITOR, _hdc: HDC, _rect: *mut RECT, lparam: LPARAM) -> BOOL {
    let vec_ptr = lparam.0 as *mut Vec<EnumMonEntry>;
    if vec_ptr.is_null() {
        return BOOL(0);
    }
    // SAFETY: `MONITORINFOEXW` is a plain-old-data C struct valid when zeroed.
    let mut mi_ex: MONITORINFOEXW = unsafe { zeroed() };
    mi_ex.monitorInfo.cbSize = u32::try_from(size_of::<MONITORINFOEXW>()).unwrap_or(u32::MAX);
    // SAFETY: `mi_ex` begins with `MONITORINFO` whose `cbSize` is set to `size_of::<MONITORINFOEXW>()`.
    let got_info = unsafe { GetMonitorInfoW(hmon, (&raw mut mi_ex).cast::<MONITORINFO>()) }.as_bool();
    if got_info {
        let device_name = utf16_cstr(&mi_ex.szDevice);
        let primary_hint = (mi_ex.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;
        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        // SAFETY: `dpi_x` and `dpi_y` are valid stack `u32` out-pointers for `hmon`.
        let dpi_ok = unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &raw mut dpi_x, &raw mut dpi_y) }.is_ok();
        let scale_pct = if dpi_ok && dpi_x > 0 {
            u32::try_from((u64::from(dpi_x) * 100 + 48) / 96).unwrap_or(u32::MAX)
        } else {
            100
        };
        // SAFETY: `vec_ptr` points to `list` on `enumerate_hmonitors`'s stack frame and is accessed synchronously.
        let list = unsafe { &mut *vec_ptr };
        list.push(EnumMonEntry {
            hmonitor: hmon.0 as isize,
            device_name,
            primary_hint,
            scale_pct,
        });
    }
    BOOL(1)
}

fn enumerate_hmonitors() -> Vec<EnumMonEntry> {
    let mut list: Vec<EnumMonEntry> = Vec::new();
    // SAFETY: `list` outlives the synchronous `EnumDisplayMonitors` enumeration.
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect_hmonitors_proc),
            LPARAM((&raw mut list) as isize),
        );
    }
    list
}

fn extract_pnp_id_from_device_path(path: &str) -> Option<String> {
    // Example: \\?\DISPLAY#ACI27CC#5&2de1bb75&0&UID4352#{e6f07b5f-...}
    let upper = path.to_ascii_uppercase();
    if let Some(after) = upper.split("DISPLAY#").nth(1)
        && let Some(pnp) = after.split('#').next()
        && !pnp.is_empty()
    {
        return Some(pnp.to_string());
    }
    if let Some(after) = upper.split("MONITOR\\").nth(1)
        && let Some(pnp) = after.split('\\').next()
        && !pnp.is_empty()
    {
        return Some(pnp.to_string());
    }
    None
}

fn current_devmode_for_device(device_name: &str) -> WinctlResult<DEVMODEW> {
    let dev_h = HSTRING::from(device_name);
    // SAFETY: `DEVMODEW` is a plain-old-data C struct valid when zeroed.
    let mut dm: DEVMODEW = unsafe { zeroed() };
    dm.dmSize = u16::try_from(size_of::<DEVMODEW>()).unwrap_or(u16::MAX);
    // SAFETY: `dev_h` is NUL-terminated UTF-16 and `dm` has `dmSize` properly initialized.
    let ok = unsafe {
        EnumDisplaySettingsExW(
            PCWSTR(dev_h.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &raw mut dm,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
    };
    if !ok.as_bool() {
        return Err(WinctlError::HardwareUnavailable(format!(
            "EnumDisplaySettingsExW failed for '{device_name}'"
        )));
    }
    Ok(dm)
}

fn query_reg_binary_opt(hkey: HKEY, value_name: &str) -> Option<Vec<u8>> {
    let name_h = HSTRING::from(value_name);
    let mut reg_type = REG_VALUE_TYPE(0);
    let mut byte_len = 0u32;
    // SAFETY: Queries required byte size and type of `name_h` under valid `hkey`.
    let st = unsafe {
        RegQueryValueExW(
            hkey,
            &name_h,
            None,
            Some(&raw mut reg_type),
            None,
            Some(&raw mut byte_len),
        )
    };
    if st != ERROR_SUCCESS || reg_type != REG_BINARY || byte_len == 0 {
        return None;
    }
    let mut buf = vec![0u8; byte_len as usize];
    // SAFETY: `buf` is allocated with `byte_len` bytes matching `byte_len` passed to `RegQueryValueExW`.
    let read_st = unsafe {
        RegQueryValueExW(
            hkey,
            &name_h,
            None,
            Some(&raw mut reg_type),
            Some(buf.as_mut_ptr()),
            Some(&raw mut byte_len),
        )
    };
    if read_st != ERROR_SUCCESS {
        return None;
    }
    buf.truncate(byte_len as usize);
    Some(buf)
}

fn enum_reg_subkeys(hkey: HKEY) -> Vec<String> {
    let mut out = Vec::new();
    let mut idx = 0u32;
    loop {
        let mut buf = vec![0u16; 256];
        let mut len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        // SAFETY: `hkey` is open and `buf` has capacity `len` (256 UTF-16 code units).
        let st = unsafe {
            RegEnumKeyExW(
                hkey,
                idx,
                Some(PWSTR(buf.as_mut_ptr())),
                &raw mut len,
                None,
                None,
                None,
                None,
            )
        };
        idx += 1;
        if st == ERROR_NO_MORE_ITEMS {
            break;
        }
        if st == ERROR_MORE_DATA || st != ERROR_SUCCESS {
            continue;
        }
        out.push(String::from_utf16_lossy(&buf[..len as usize]));
    }
    out
}

fn active_display_interface_paths() -> HashSet<String> {
    let mut set = HashSet::new();
    for meta in query_ccd_source_to_target().into_values() {
        if !meta.monitor_device_path.is_empty() {
            set.insert(meta.monitor_device_path.to_ascii_lowercase());
        }
    }
    let mut dev_idx = 0u32;
    loop {
        // SAFETY: `DISPLAY_DEVICEW` is a plain-old-data C struct valid when zeroed.
        let mut dd: DISPLAY_DEVICEW = unsafe { zeroed() };
        dd.cb = u32::try_from(size_of::<DISPLAY_DEVICEW>()).unwrap_or(u32::MAX);
        // SAFETY: `dd.cb` is initialized to `size_of::<DISPLAY_DEVICEW>()` for display adapter enumeration.
        let has_dev = unsafe { EnumDisplayDevicesW(PCWSTR::null(), dev_idx, &raw mut dd, 0) }.as_bool();
        if !has_dev {
            break;
        }
        dev_idx += 1;
        let active = (dd.StateFlags & DISPLAY_DEVICE_ACTIVE).0 != 0;
        if !active {
            continue;
        }
        let adapter_name = utf16_cstr(&dd.DeviceName);
        let adapter_h = HSTRING::from(adapter_name.as_str());
        let mut mon_idx = 0u32;
        loop {
            // SAFETY: `DISPLAY_DEVICEW` is a plain-old-data C struct valid when zeroed.
            let mut mdd: DISPLAY_DEVICEW = unsafe { zeroed() };
            mdd.cb = u32::try_from(size_of::<DISPLAY_DEVICEW>()).unwrap_or(u32::MAX);
            // SAFETY: `adapter_h` is NUL-terminated UTF-16 and `mdd.cb` is initialized.
            let has_mon = unsafe {
                EnumDisplayDevicesW(
                    PCWSTR(adapter_h.as_ptr()),
                    mon_idx,
                    &raw mut mdd,
                    EDD_GET_DEVICE_INTERFACE_NAME,
                )
            }
            .as_bool();
            if !has_mon {
                break;
            }
            mon_idx += 1;
            if (mdd.StateFlags & DISPLAY_DEVICE_ACTIVE).0 != 0 {
                let id = utf16_cstr(&mdd.DeviceID);
                if !id.is_empty() {
                    set.insert(id.to_ascii_lowercase());
                }
            }
        }
    }
    set
}

impl DisplayBackend for Win32DisplayBackend {
    fn list_monitors(&self) -> WinctlResult<Vec<MonitorTopologyInfo>> {
        let ccd_map = query_ccd_source_to_target();
        let hmonitors = enumerate_hmonitors();
        let mut out = Vec::new();
        let mut idx = 0u32;

        loop {
            // SAFETY: `DISPLAY_DEVICEW` is a plain-old-data C struct valid when zeroed.
            let mut dd: DISPLAY_DEVICEW = unsafe { zeroed() };
            dd.cb = u32::try_from(size_of::<DISPLAY_DEVICEW>()).unwrap_or(u32::MAX);
            // SAFETY: `dd.cb` is initialized to `size_of::<DISPLAY_DEVICEW>()`.
            let has_adapter = unsafe { EnumDisplayDevicesW(PCWSTR::null(), idx, &raw mut dd, 0) }.as_bool();
            if !has_adapter {
                break;
            }
            idx += 1;

            // Skip virtual mirroring drivers; surface real/RDP outputs gracefully
            if (dd.StateFlags & DISPLAY_DEVICE_MIRRORING_DRIVER).0 != 0
                && (dd.StateFlags & DISPLAY_DEVICE_RDPUDD).0 == 0
            {
                continue;
            }

            let device_name = utf16_cstr(&dd.DeviceName);
            let adapter_string = utf16_cstr(&dd.DeviceString);
            let active = (dd.StateFlags & DISPLAY_DEVICE_ACTIVE).0 != 0;
            let primary_flag = (dd.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE).0 != 0;

            let dev_h = HSTRING::from(device_name.as_str());
            // SAFETY: `DISPLAY_DEVICEW` is a plain-old-data C struct valid when zeroed.
            let mut mon_dd: DISPLAY_DEVICEW = unsafe { zeroed() };
            mon_dd.cb = u32::try_from(size_of::<DISPLAY_DEVICEW>()).unwrap_or(u32::MAX);
            // SAFETY: `dev_h` is NUL-terminated UTF-16 and `mon_dd.cb` is initialized.
            let has_mon = unsafe {
                EnumDisplayDevicesW(
                    PCWSTR(dev_h.as_ptr()),
                    0,
                    &raw mut mon_dd,
                    EDD_GET_DEVICE_INTERFACE_NAME,
                )
            }
            .as_bool();
            let dev_iface = if has_mon {
                utf16_cstr(&mon_dd.DeviceID)
            } else {
                String::new()
            };
            let mon_string = if has_mon {
                utf16_cstr(&mon_dd.DeviceString)
            } else {
                String::new()
            };

            let ccd = ccd_map.get(&device_name);
            let device_interface_id = ccd
                .map(|m| m.monitor_device_path.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or(dev_iface);
            let friendly_name = ccd
                .map(|m| m.friendly_name.clone())
                .filter(|s| !s.is_empty())
                .or_else(|| (!mon_string.is_empty()).then_some(mon_string))
                .unwrap_or_else(|| adapter_string.clone());
            let monitor_id =
                extract_pnp_id_from_device_path(&device_interface_id).unwrap_or_else(|| utf16_cstr(&dd.DeviceID));

            // SAFETY: `DEVMODEW` is a plain-old-data C struct valid when zeroed.
            let mut dm: DEVMODEW = unsafe { zeroed() };
            dm.dmSize = u16::try_from(size_of::<DEVMODEW>()).unwrap_or(u16::MAX);
            // SAFETY: `dev_h` is NUL-terminated UTF-16 and `dm.dmSize` is initialized.
            let has_mode = unsafe {
                EnumDisplaySettingsExW(
                    PCWSTR(dev_h.as_ptr()),
                    ENUM_CURRENT_SETTINGS,
                    &raw mut dm,
                    ENUM_DISPLAY_SETTINGS_FLAGS(0),
                )
            }
            .as_bool();

            let (width, height, pos_x, pos_y, orientation, bpp, refresh_hz) = if has_mode {
                // SAFETY: Display `DEVMODEW` populated by `EnumDisplaySettingsExW` uses the `Anonymous2` display union arm.
                let pos = unsafe { dm.Anonymous1.Anonymous2.dmPosition };
                // SAFETY: Display `DEVMODEW` populated by `EnumDisplaySettingsExW` uses the `Anonymous2` orientation field.
                let ori = unsafe { dm.Anonymous1.Anonymous2.dmDisplayOrientation };
                (
                    dm.dmPelsWidth,
                    dm.dmPelsHeight,
                    pos.x,
                    pos.y,
                    orientation_from_dmdo(ori),
                    dm.dmBitsPerPel,
                    dm.dmDisplayFrequency,
                )
            } else {
                (0, 0, 0, 0, MonitorOrientation::Deg0, 0, 0)
            };

            let hmon_match = hmonitors
                .iter()
                .find(|h| h.device_name.eq_ignore_ascii_case(&device_name));
            let scale_pct = hmon_match.map(|h| h.scale_pct).unwrap_or(100);
            let primary = primary_flag || hmon_match.is_some_and(|h| h.primary_hint);

            out.push(MonitorTopologyInfo {
                monitor_id,
                device_name,
                friendly_name,
                device_interface_id,
                primary,
                active,
                width,
                height,
                position_x: pos_x,
                position_y: pos_y,
                orientation,
                bpp,
                refresh_hz,
                scale_pct,
            });
        }

        Ok(out)
    }

    fn apply_monitor_action(&self, op: &MonitorApplyOp) -> WinctlResult<MonitorApplyResult> {
        let monitors = self.list_monitors()?;
        if monitors.is_empty() {
            return Err(WinctlError::HardwareUnavailable(
                "no display outputs available".to_string(),
            ));
        }

        let mut restart_required = false;
        let (op_name, target_label, msg) = match op {
            MonitorApplyOp::SetPrimary { target } => {
                let idx = resolve_monitor_index(&monitors, target)?;
                let target_mon = &monitors[idx];
                if !target_mon.active {
                    return Err(WinctlError::InvalidInput(format!(
                        "cannot set inactive monitor '{}' as primary",
                        target_mon.device_name
                    )));
                }
                let shift_x = target_mon.position_x;
                let shift_y = target_mon.position_y;
                let target_device_name = target_mon.device_name.clone();
                let prior_profile = MonitorConfigProfile {
                    monitors: topology_to_config_entries(&monitors),
                };
                let active_monitors: Vec<&MonitorTopologyInfo> = monitors.iter().filter(|m| m.active).collect();

                restart_required |= apply_staged_display_sequence(
                    &mut (),
                    &active_monitors,
                    |_, _, m| {
                        let dev_h = HSTRING::from(m.device_name.as_str());
                        let mut dm = current_devmode_for_device(&m.device_name)?;
                        dm.dmFields |= DM_POSITION;
                        dm.Anonymous1.Anonymous2.dmPosition = POINTL {
                            x: m.position_x - shift_x,
                            y: m.position_y - shift_y,
                        };
                        let mut flags = CDS_UPDATEREGISTRY | CDS_NORESET;
                        if m.device_name.eq_ignore_ascii_case(&target_device_name) {
                            flags |= CDS_SET_PRIMARY;
                        }
                        // SAFETY: Stages registry `DEVMODEW` update for `dev_h` without resetting display mode yet.
                        let rc = unsafe {
                            ChangeDisplaySettingsExW(PCWSTR(dev_h.as_ptr()), Some(&raw const dm), None, flags, None)
                        };
                        map_disp_change(rc, "ChangeDisplaySettingsExW(SetPrimary stage)")
                    },
                    |_| {
                        // SAFETY: Commits all previously staged `CDS_NORESET` display changes atomically.
                        let commit = unsafe { ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_TYPE(0), None) };
                        map_disp_change(commit, "ChangeDisplaySettingsExW(SetPrimary commit)")
                    },
                    |_| apply_monitor_profile_win32(&prior_profile).map(|_| ()),
                )?;
                (
                    "set_primary".to_string(),
                    target_device_name.clone(),
                    format!("Set {target_device_name} as primary monitor"),
                )
            }
            MonitorApplyOp::Enable { target } => {
                let idx = resolve_monitor_index(&monitors, target)?;
                let m = &monitors[idx];
                let dev_h = HSTRING::from(m.device_name.as_str());
                // SAFETY: `DEVMODEW` is a plain-old-data C struct valid when zeroed.
                let mut dm: DEVMODEW = unsafe { zeroed() };
                dm.dmSize = u16::try_from(size_of::<DEVMODEW>()).unwrap_or(u16::MAX);
                // SAFETY: Queries current display settings for `dev_h` into initialized `dm`.
                let cur_ok = unsafe {
                    EnumDisplaySettingsExW(
                        PCWSTR(dev_h.as_ptr()),
                        ENUM_CURRENT_SETTINGS,
                        &raw mut dm,
                        ENUM_DISPLAY_SETTINGS_FLAGS(0),
                    )
                }
                .as_bool();
                if !cur_ok {
                    // SAFETY: Falls back to registry-stored display settings for `dev_h` into initialized `dm`.
                    let _ = unsafe {
                        EnumDisplaySettingsExW(
                            PCWSTR(dev_h.as_ptr()),
                            windows::Win32::Graphics::Gdi::ENUM_REGISTRY_SETTINGS,
                            &raw mut dm,
                            ENUM_DISPLAY_SETTINGS_FLAGS(0),
                        )
                    };
                }
                if dm.dmPelsWidth == 0 || dm.dmPelsHeight == 0 {
                    dm.dmPelsWidth = if m.width > 0 { m.width } else { 1920 };
                    dm.dmPelsHeight = if m.height > 0 { m.height } else { 1080 };
                }
                dm.dmFields |= DM_PELSWIDTH | DM_PELSHEIGHT | DM_POSITION;
                // SAFETY: Dry-tests `dm` with `CDS_TEST` before applying.
                let test_rc = unsafe {
                    ChangeDisplaySettingsExW(PCWSTR(dev_h.as_ptr()), Some(&raw const dm), None, CDS_TEST, None)
                };
                let _ = map_disp_change(test_rc, "ChangeDisplaySettingsExW(Enable test)")?;
                // SAFETY: Applies validated `dm` to `dev_h`.
                let apply_rc = unsafe {
                    ChangeDisplaySettingsExW(
                        PCWSTR(dev_h.as_ptr()),
                        Some(&raw const dm),
                        None,
                        CDS_UPDATEREGISTRY | CDS_RESET,
                        None,
                    )
                };
                restart_required = map_disp_change(apply_rc, "ChangeDisplaySettingsExW(Enable)")?;
                (
                    "enable".to_string(),
                    m.device_name.clone(),
                    format!("Enabled {}", m.device_name),
                )
            }
            MonitorApplyOp::Disable { target } => {
                let idx = resolve_monitor_index(&monitors, target)?;
                let m = &monitors[idx];
                let active_count = monitors.iter().filter(|x| x.active).count();
                if m.active && active_count <= 1 {
                    return Err(WinctlError::InvalidInput(
                        "refusing to disable the last active monitor".to_string(),
                    ));
                }
                let dev_h = HSTRING::from(m.device_name.as_str());
                // SAFETY: `DEVMODEW` is a plain-old-data C struct valid when zeroed.
                let mut dm: DEVMODEW = unsafe { zeroed() };
                dm.dmSize = u16::try_from(size_of::<DEVMODEW>()).unwrap_or(u16::MAX);
                dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_POSITION;
                dm.dmPelsWidth = 0;
                dm.dmPelsHeight = 0;
                // SAFETY: Detaches `dev_h` from desktop by applying 0x0 `DEVMODEW`.
                let apply_rc = unsafe {
                    ChangeDisplaySettingsExW(
                        PCWSTR(dev_h.as_ptr()),
                        Some(&raw const dm),
                        None,
                        CDS_UPDATEREGISTRY | CDS_RESET,
                        None,
                    )
                };
                restart_required = map_disp_change(apply_rc, "ChangeDisplaySettingsExW(Disable)")?;
                (
                    "disable".to_string(),
                    m.device_name.clone(),
                    format!("Disabled {}", m.device_name),
                )
            }
            MonitorApplyOp::Move { target, x, y } => {
                let idx = resolve_monitor_index(&monitors, target)?;
                let m = &monitors[idx];
                let dev_h = HSTRING::from(m.device_name.as_str());
                let mut dm = current_devmode_for_device(&m.device_name)?;
                dm.dmFields |= DM_POSITION;
                dm.Anonymous1.Anonymous2.dmPosition = POINTL { x: *x, y: *y };
                // SAFETY: Dry-tests `dm` position change via `CDS_TEST`.
                let test_rc = unsafe {
                    ChangeDisplaySettingsExW(PCWSTR(dev_h.as_ptr()), Some(&raw const dm), None, CDS_TEST, None)
                };
                let _ = map_disp_change(test_rc, "ChangeDisplaySettingsExW(Move test)")?;
                // SAFETY: Applies validated `dm` position change to `dev_h`.
                let apply_rc = unsafe {
                    ChangeDisplaySettingsExW(
                        PCWSTR(dev_h.as_ptr()),
                        Some(&raw const dm),
                        None,
                        CDS_UPDATEREGISTRY | CDS_RESET,
                        None,
                    )
                };
                restart_required = map_disp_change(apply_rc, "ChangeDisplaySettingsExW(Move)")?;
                (
                    "move".to_string(),
                    m.device_name.clone(),
                    format!("Moved {} to ({x}, {y})", m.device_name),
                )
            }
            MonitorApplyOp::SetResolution {
                target,
                width,
                height,
                refresh_hz,
                bpp,
            } => {
                let idx = resolve_monitor_index(&monitors, target)?;
                let m = &monitors[idx];
                let dev_h = HSTRING::from(m.device_name.as_str());
                let mut dm = current_devmode_for_device(&m.device_name)?;
                dm.dmFields |= DM_PELSWIDTH | DM_PELSHEIGHT;
                dm.dmPelsWidth = *width;
                dm.dmPelsHeight = *height;
                if let Some(hz) = refresh_hz {
                    dm.dmFields |= DM_DISPLAYFREQUENCY;
                    dm.dmDisplayFrequency = *hz;
                }
                if let Some(bits) = bpp {
                    dm.dmFields |= DM_BITSPERPEL;
                    dm.dmBitsPerPel = *bits;
                }
                // SAFETY: Dry-tests `dm` resolution change via `CDS_TEST`.
                let test_rc = unsafe {
                    ChangeDisplaySettingsExW(PCWSTR(dev_h.as_ptr()), Some(&raw const dm), None, CDS_TEST, None)
                };
                let _ = map_disp_change(test_rc, "ChangeDisplaySettingsExW(SetResolution test)")?;
                // SAFETY: Applies validated `dm` resolution change to `dev_h`.
                let apply_rc = unsafe {
                    ChangeDisplaySettingsExW(
                        PCWSTR(dev_h.as_ptr()),
                        Some(&raw const dm),
                        None,
                        CDS_UPDATEREGISTRY | CDS_RESET,
                        None,
                    )
                };
                restart_required = map_disp_change(apply_rc, "ChangeDisplaySettingsExW(SetResolution)")?;
                (
                    "set_resolution".to_string(),
                    m.device_name.clone(),
                    format!("Set {} resolution to {}x{}", m.device_name, width, height),
                )
            }
            MonitorApplyOp::SetOrientation { target, orientation } => {
                let idx = resolve_monitor_index(&monitors, target)?;
                let m = &monitors[idx];
                let dev_h = HSTRING::from(m.device_name.as_str());
                let mut dm = current_devmode_for_device(&m.device_name)?;
                // SAFETY: Display `DEVMODEW` returned by `current_devmode_for_device` has `Anonymous2` populated.
                let old_ori = orientation_from_dmdo(unsafe { dm.Anonymous1.Anonymous2.dmDisplayOrientation });
                if old_ori.is_portrait_rotated() != orientation.is_portrait_rotated() {
                    std::mem::swap(&mut dm.dmPelsWidth, &mut dm.dmPelsHeight);
                    dm.dmFields |= DM_PELSWIDTH | DM_PELSHEIGHT;
                }
                dm.dmFields |= DM_DISPLAYORIENTATION;
                dm.Anonymous1.Anonymous2.dmDisplayOrientation = dmdo_from_orientation(*orientation);
                // SAFETY: Dry-tests `dm` orientation change via `CDS_TEST`.
                let test_rc = unsafe {
                    ChangeDisplaySettingsExW(PCWSTR(dev_h.as_ptr()), Some(&raw const dm), None, CDS_TEST, None)
                };
                let _ = map_disp_change(test_rc, "ChangeDisplaySettingsExW(SetOrientation test)")?;
                // SAFETY: Applies validated `dm` orientation change to `dev_h`.
                let apply_rc = unsafe {
                    ChangeDisplaySettingsExW(
                        PCWSTR(dev_h.as_ptr()),
                        Some(&raw const dm),
                        None,
                        CDS_UPDATEREGISTRY | CDS_RESET,
                        None,
                    )
                };
                restart_required = map_disp_change(apply_rc, "ChangeDisplaySettingsExW(SetOrientation)")?;
                (
                    "set_orientation".to_string(),
                    m.device_name.clone(),
                    format!("Rotated {} to {}", m.device_name, orientation),
                )
            }
            MonitorApplyOp::SaveConfig { .. } => (
                "save_config".to_string(),
                "all".to_string(),
                "Captured live monitor configuration".to_string(),
            ),
            MonitorApplyOp::LoadConfig { profile } => {
                if profile.monitors.is_empty() || !profile.monitors.iter().any(|m| m.active) {
                    return Err(WinctlError::InvalidInput(
                        "monitor profile must include at least one active monitor".to_string(),
                    ));
                }
                let prior_profile = MonitorConfigProfile {
                    monitors: topology_to_config_entries(&monitors),
                };
                restart_required |= apply_staged_display_sequence(
                    &mut (),
                    &profile.monitors,
                    |_, _, entry| stage_monitor_entry_win32(entry, "ChangeDisplaySettingsExW(LoadConfig stage)"),
                    |_| {
                        // SAFETY: Commits all staged `LoadConfig` display settings atomically.
                        let commit = unsafe { ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_TYPE(0), None) };
                        map_disp_change(commit, "ChangeDisplaySettingsExW(LoadConfig commit)")
                    },
                    |_| apply_monitor_profile_win32(&prior_profile).map(|_| ()),
                )?;
                (
                    "load_config".to_string(),
                    "profile".to_string(),
                    format!("Applied monitor configuration ({} monitors)", profile.monitors.len()),
                )
            }
        };

        let updated = self.list_monitors().unwrap_or(monitors);
        Ok(MonitorApplyResult {
            operation: op_name,
            target: target_label,
            message: msg,
            restart_required,
            topology: topology_to_config_entries(&updated),
        })
    }

    fn list_edid_records(&self) -> WinctlResult<Vec<RawEdidEntry>> {
        let root_h = HSTRING::from(DISPLAY_ENUM_ROOT);
        let mut root_key = HKEY::default();
        // SAFETY: Opens `HKLM\SYSTEM\CurrentControlSet\Enum\DISPLAY` read-only into `root_key`, closed by `OwnedHKey`.
        let st = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, &root_h, None, KEY_READ, &raw mut root_key) };
        if st == ERROR_FILE_NOT_FOUND || st == ERROR_NOT_FOUND {
            return Ok(Vec::new());
        }
        if st != ERROR_SUCCESS {
            return Err(map_win32_status(st.0, "RegOpenKeyExW(Enum\\DISPLAY)"));
        }
        let _root_guard = OwnedHKey(root_key);

        let active_paths = active_display_interface_paths();
        let mut records = Vec::new();

        for monitor_id in enum_reg_subkeys(root_key) {
            let mon_h = HSTRING::from(monitor_id.as_str());
            let mut mon_key = HKEY::default();
            // SAFETY: Opens child subkey `mon_h` under valid `root_key` with `KEY_READ`.
            let open_mon = unsafe { RegOpenKeyExW(root_key, &mon_h, None, KEY_READ, &raw mut mon_key) };
            if open_mon != ERROR_SUCCESS {
                continue;
            }
            let _mon_guard = OwnedHKey(mon_key);

            for instance_id in enum_reg_subkeys(mon_key) {
                let dp_subpath = format!("{instance_id}\\Device Parameters");
                let dp_h = HSTRING::from(dp_subpath.as_str());
                let mut dp_key = HKEY::default();
                // SAFETY: Opens `Device Parameters` subkey under valid `mon_key` with `KEY_READ`.
                let open_dp = unsafe { RegOpenKeyExW(mon_key, &dp_h, None, KEY_READ, &raw mut dp_key) };
                if open_dp != ERROR_SUCCESS {
                    continue;
                }
                let _dp_guard = OwnedHKey(dp_key);

                let Some(raw_bytes) =
                    query_reg_binary_opt(dp_key, "EDID").or_else(|| query_reg_binary_opt(dp_key, "BAD_EDID"))
                else {
                    continue;
                };

                let marker = format!("display#{monitor_id}#{instance_id}").to_ascii_lowercase();
                let alt_marker = format!("display\\{monitor_id}\\{instance_id}").to_ascii_lowercase();
                let matched_path = active_paths
                    .iter()
                    .find(|p| p.contains(&marker) || p.contains(&alt_marker))
                    .cloned();
                let active = matched_path.is_some();

                records.push(RawEdidEntry {
                    registry_path: format!("HKLM\\{DISPLAY_ENUM_ROOT}\\{monitor_id}\\{dp_subpath}\\EDID"),
                    monitor_id: monitor_id.clone(),
                    instance_id,
                    device_interface_id: matched_path.unwrap_or_default(),
                    active,
                    raw_bytes,
                });
            }
        }

        Ok(records)
    }

    fn query_ddc_vcp(&self, monitor_selector: Option<&str>) -> WinctlResult<Vec<DdcMonitorSnapshot>> {
        let topology = self.list_monitors().unwrap_or_default();
        let hmons = enumerate_hmonitors();
        if hmons.is_empty() {
            return Err(WinctlError::HardwareUnavailable(
                "no HMONITOR instances available for DDC/CI".to_string(),
            ));
        }

        let probe_codes: &[u8] = &[0x10, 0x12, 0x14, 0x16, 0x18, 0x1A, 0x60, 0x62, 0x8D, 0xB6, 0xD6, 0xDF];
        let mut out = Vec::new();

        for hm in hmons {
            let topo_match = topology
                .iter()
                .find(|m| m.device_name.eq_ignore_ascii_case(&hm.device_name));
            let monitor_id = topo_match
                .map(|m| m.monitor_id.clone())
                .unwrap_or_else(|| hm.device_name.clone());
            let friendly = topo_match
                .map(|m| m.friendly_name.clone())
                .unwrap_or_else(|| hm.device_name.clone());

            if let Some(sel) = monitor_selector {
                let lower = sel.trim().to_ascii_lowercase();
                if !monitor_id.to_ascii_lowercase().contains(&lower)
                    && !friendly.to_ascii_lowercase().contains(&lower)
                    && !hm.device_name.to_ascii_lowercase().contains(&lower)
                {
                    continue;
                }
            }

            let hmonitor = HMONITOR(hm.hmonitor as *mut c_void);
            let mut count = 0u32;
            // SAFETY: Queries physical monitor count for `hmonitor` into stack `count`.
            let count_res = unsafe { GetNumberOfPhysicalMonitorsFromHMONITOR(hmonitor, &raw mut count) };
            if count_res.is_err() || count == 0 {
                continue;
            }
            let mut phys = vec![PHYSICAL_MONITOR::default(); count as usize];
            // SAFETY: `phys` has length `count` as required by `GetPhysicalMonitorsFromHMONITOR`; destroyed by `OwnedPhysicalMonitors`.
            let get_res = unsafe { GetPhysicalMonitorsFromHMONITOR(hmonitor, &mut phys) };
            if get_res.is_err() {
                continue;
            }
            let _guard = OwnedPhysicalMonitors(phys.clone());

            for pm in &phys {
                let hphys = pm.hPhysicalMonitor;
                let desc_buf = pm.szPhysicalMonitorDescription;
                let desc = utf16_cstr(&desc_buf);
                let mon_name = if friendly.is_empty() { desc } else { friendly.clone() };

                let mut cap_len = 0u32;
                // SAFETY: Queries DDC/CI capabilities string length for valid physical monitor handle `hphys`.
                let has_cap_len = unsafe { GetCapabilitiesStringLength(hphys, &raw mut cap_len) } != 0 && cap_len > 1;
                let capabilities_raw = if has_cap_len {
                    let mut buf = vec![0u8; cap_len as usize];
                    // SAFETY: `buf` has length `cap_len` returned by `GetCapabilitiesStringLength`.
                    let got_caps = unsafe { CapabilitiesRequestAndCapabilitiesReply(hphys, &mut buf) } != 0;
                    if got_caps {
                        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                        Some(String::from_utf8_lossy(&buf[..end]).to_string())
                    } else {
                        None
                    }
                } else {
                    None
                };

                let parsed_caps = capabilities_raw
                    .as_deref()
                    .and_then(|s| parse_capabilities_string(s).ok());

                let mut codes: Vec<u8> = if let Some(ref pc) = parsed_caps {
                    if pc.vcp.is_empty() {
                        probe_codes.to_vec()
                    } else {
                        pc.vcp.keys().copied().collect()
                    }
                } else {
                    probe_codes.to_vec()
                };
                codes.sort_unstable();
                codes.dedup();

                let mut readings = Vec::new();
                for code in codes {
                    let mut vct = MC_VCP_CODE_TYPE(0);
                    let mut cur = 0u32;
                    let mut max = 0u32;
                    // SAFETY: Reads VCP feature `code` on valid `hphys` into stack out-pointers `vct`, `cur`, and `max`.
                    let vcp_ok = unsafe {
                        GetVCPFeatureAndVCPFeatureReply(
                            hphys,
                            code,
                            Some(&raw mut vct),
                            &raw mut cur,
                            Some(&raw mut max),
                        )
                    } != 0;
                    if vcp_ok {
                        let dict = vcp_code_info(code);
                        let possible = parsed_caps
                            .as_ref()
                            .and_then(|c| c.vcp.get(&code))
                            .cloned()
                            .unwrap_or_default();
                        readings.push(DdcVcpReading {
                            vcp_code: code,
                            vcp_name: dict
                                .map(|d| d.name.to_string())
                                .unwrap_or_else(|| format!("VCP {code:#04X}")),
                            current_value: cur,
                            max_value: max,
                            is_momentary: vct == MC_MOMENTARY,
                            possible_values: possible,
                            read_only: dict.is_some_and(|d| d.read_only),
                        });
                    }
                }

                out.push(DdcMonitorSnapshot {
                    monitor_id: monitor_id.clone(),
                    monitor_name: mon_name,
                    device_name: hm.device_name.clone(),
                    capabilities_raw,
                    vcp_readings: readings,
                });
            }
        }

        if out.is_empty() {
            return Err(WinctlError::HardwareUnavailable(
                "no DDC/CI physical monitors responded on this display session".to_string(),
            ));
        }
        Ok(out)
    }

    fn set_ddc_vcp(&self, req: &DdcSetVcpRequest) -> WinctlResult<DdcSetVcpResult> {
        let topology = self.list_monitors().unwrap_or_default();
        let hmons = enumerate_hmonitors();
        let lower = req.monitor.trim().to_ascii_lowercase();

        for hm in hmons {
            let topo_match = topology
                .iter()
                .find(|m| m.device_name.eq_ignore_ascii_case(&hm.device_name));
            let monitor_id = topo_match
                .map(|m| m.monitor_id.clone())
                .unwrap_or_else(|| hm.device_name.clone());
            let friendly = topo_match
                .map(|m| m.friendly_name.clone())
                .unwrap_or_else(|| hm.device_name.clone());

            if !monitor_id.to_ascii_lowercase().contains(&lower)
                && !friendly.to_ascii_lowercase().contains(&lower)
                && !hm.device_name.to_ascii_lowercase().contains(&lower)
            {
                continue;
            }

            let hmonitor = HMONITOR(hm.hmonitor as *mut c_void);
            let mut count = 0u32;
            // SAFETY: Queries physical monitor count for `hmonitor` into stack `count`.
            unsafe { GetNumberOfPhysicalMonitorsFromHMONITOR(hmonitor, &raw mut count) }
                .map_err(|e| map_win32_err(e, "GetNumberOfPhysicalMonitorsFromHMONITOR"))?;
            if count == 0 {
                continue;
            }
            let mut phys = vec![PHYSICAL_MONITOR::default(); count as usize];
            // SAFETY: `phys` has length `count` and handles are destroyed by `OwnedPhysicalMonitors`.
            unsafe { GetPhysicalMonitorsFromHMONITOR(hmonitor, &mut phys) }
                .map_err(|e| map_win32_err(e, "GetPhysicalMonitorsFromHMONITOR"))?;
            let _guard = OwnedPhysicalMonitors(phys.clone());

            if let Some(pm) = phys.first() {
                let hphys = pm.hPhysicalMonitor;
                let mut prev = 0u32;
                // SAFETY: Queries previous value of `req.vcp_code` on valid `hphys` into stack `prev`.
                let prev_ok =
                    unsafe { GetVCPFeatureAndVCPFeatureReply(hphys, req.vcp_code, None, &raw mut prev, None) } != 0;
                let prev_opt = if prev_ok { Some(prev) } else { None };

                // SAFETY: Sends DDC/CI VCP write command `(req.vcp_code, req.value)` to valid `hphys`.
                let set_rc = unsafe { SetVCPFeature(hphys, req.vcp_code, req.value) };
                if set_rc == 0 {
                    let err = windows::core::Error::from_thread();
                    return Err(WinctlError::HardwareUnavailable(format!(
                        "SetVCPFeature({:#04X}, {}) failed on '{}': {}",
                        req.vcp_code,
                        req.value,
                        friendly,
                        err.message()
                    )));
                }

                let vcp_name = vcp_code_info(req.vcp_code)
                    .map(|d| d.name.to_string())
                    .unwrap_or_else(|| format!("VCP {:#04X}", req.vcp_code));

                return Ok(DdcSetVcpResult {
                    monitor_id,
                    monitor_name: friendly,
                    vcp_code: req.vcp_code,
                    vcp_name,
                    previous_value: prev_opt,
                    new_value: req.value,
                });
            }
        }

        let _ = HMODULE::default();
        let _ = WIN32_ERROR(0);
        Err(WinctlError::HardwareUnavailable(format!(
            "no DDC/CI physical monitor matched '{}'",
            req.monitor
        )))
    }
}

fn stage_monitor_entry_win32(entry: &MonitorConfigEntry, context: &str) -> WinctlResult<bool> {
    let dev_h = HSTRING::from(entry.name.as_str());
    let mut dm = current_devmode_for_device(&entry.name).unwrap_or_else(|_| {
        // SAFETY: `DEVMODEW` is a plain-old-data C struct valid when zeroed.
        let mut d: DEVMODEW = unsafe { zeroed() };
        d.dmSize = u16::try_from(size_of::<DEVMODEW>()).unwrap_or(u16::MAX);
        d
    });
    dm.dmFields |=
        DM_POSITION | DM_DISPLAYORIENTATION | DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL | DM_DISPLAYFREQUENCY;
    dm.Anonymous1.Anonymous2.dmPosition = POINTL {
        x: entry.position_x,
        y: entry.position_y,
    };
    dm.Anonymous1.Anonymous2.dmDisplayOrientation = dmdo_from_orientation(entry.orientation);
    dm.dmPelsWidth = if entry.active { entry.width } else { 0 };
    dm.dmPelsHeight = if entry.active { entry.height } else { 0 };
    dm.dmBitsPerPel = entry.bpp;
    dm.dmDisplayFrequency = entry.display_frequency;

    let mut flags = CDS_UPDATEREGISTRY | CDS_NORESET;
    if entry.primary && entry.active {
        flags |= CDS_SET_PRIMARY;
    }
    // SAFETY: Stages registry `DEVMODEW` update for `dev_h` with `CDS_NORESET`.
    let rc = unsafe { ChangeDisplaySettingsExW(PCWSTR(dev_h.as_ptr()), Some(&raw const dm), None, flags, None) };
    map_disp_change(rc, context)
}

fn apply_monitor_profile_win32(profile: &MonitorConfigProfile) -> WinctlResult<bool> {
    let mut restart_required = false;
    for entry in &profile.monitors {
        restart_required |= stage_monitor_entry_win32(entry, "ChangeDisplaySettingsExW(Rollback stage)")?;
    }
    // SAFETY: Commits all staged rollback `DEVMODEW` entries atomically.
    let commit = unsafe { ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_TYPE(0), None) };
    restart_required |= map_disp_change(commit, "ChangeDisplaySettingsExW(Rollback commit)")?;
    Ok(restart_required)
}
