use std::collections::{BTreeSet, HashSet};
use std::mem::zeroed;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;

use winctl2rust_core::{WinctlError, WinctlResult};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, ERROR_NOT_FOUND, ERROR_SUCCESS, LPARAM};
use windows::Win32::Graphics::Gdi::{DEFAULT_CHARSET, EnumFontFamiliesExW, GetDC, LOGFONTW, TEXTMETRICW};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, IMFMediaBuffer, IMFMediaSource, IMFMediaType, IMFSample, IMFSourceReader,
    MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
    MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SOURCE_READER_FIRST_VIDEO_STREAM, MFCreateAttributes,
    MFCreateMediaType, MFCreateSourceReaderFromMediaSource, MFEnumDeviceSources, MFMediaType_Video, MFVideoFormat_NV12,
    MFVideoFormat_RGB24, MFVideoFormat_RGB32, MFVideoFormat_YUY2,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, REG_EXPAND_SZ, REG_SZ, RegEnumValueW, RegOpenKeyExW,
};
use windows::core::{GUID, HSTRING, PWSTR};

use super::guards::{
    ActivateShutdownGuard, ComApartmentGuard, MediaBufferLockGuard, MediaFoundationGuard, OwnedActivateArray,
    OwnedCoTaskPwstr, OwnedHKey, OwnedScreenDc, map_win32_err, map_win32_status,
};
use crate::backend::{InstalledFontEntry, RawVideoFrame, VideoPixelFormat, WebcamDeviceInfo};
use crate::ctrl_export::decode_utf16_nul_terminated;
use crate::fonts::font_entries_from_file;

const FONTS_REG_KEY: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Fonts";

pub(super) fn list_installed_fonts_impl() -> WinctlResult<Vec<InstalledFontEntry>> {
    let gdi_families = enumerate_gdi_font_families();

    let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".to_string());
    let fonts_dir = PathBuf::from(windir).join("Fonts");
    let local_fonts_dir = dirs::data_local_dir().map(|d| d.join("Microsoft").join("Windows").join("Fonts"));

    let mut entries = Vec::new();
    let mut seen_paths = HashSet::new();

    scan_fonts_registry_hive(
        HKEY_LOCAL_MACHINE,
        false,
        &fonts_dir,
        local_fonts_dir.as_deref(),
        &mut seen_paths,
        &mut entries,
    )?;
    scan_fonts_registry_hive(
        HKEY_CURRENT_USER,
        true,
        &fonts_dir,
        local_fonts_dir.as_deref(),
        &mut seen_paths,
        &mut entries,
    )?;

    merge_gdi_font_families(&mut entries, &gdi_families);
    Ok(entries)
}

pub(super) fn list_webcam_devices_impl() -> WinctlResult<Vec<WebcamDeviceInfo>> {
    let _com = ComApartmentGuard::init()?;
    let _mf = MediaFoundationGuard::startup()?;

    let mut attrs: Option<IMFAttributes> = None;
    // SAFETY: `attrs` is a valid stack out-pointer to receive a newly created `IMFAttributes` COM interface.
    unsafe { MFCreateAttributes(&raw mut attrs, 1) }.map_err(|e| map_win32_err(e, "MFCreateAttributes"))?;
    let attrs =
        attrs.ok_or_else(|| WinctlError::HardwareUnavailable("MFCreateAttributes returned null".to_string()))?;
    let src_type_key = MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE;
    let vidcap_guid = MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID;
    // SAFETY: `attrs` is a valid `IMFAttributes` interface and GUID pointers reference local copies.
    unsafe { attrs.SetGUID(&raw const src_type_key, &raw const vidcap_guid) }
        .map_err(|e| map_win32_err(e, "SetGUID(VIDCAP)"))?;

    let mut ptr: *mut Option<IMFActivate> = null_mut();
    let mut count = 0u32;
    // SAFETY: `attrs` specifies video capture enumeration; `ptr` and `count` are stack out-pointers freed by `OwnedActivateArray`.
    unsafe { MFEnumDeviceSources(&attrs, &raw mut ptr, &raw mut count) }
        .map_err(|e| map_win32_err(e, "MFEnumDeviceSources"))?;
    let activates = OwnedActivateArray { ptr, count };

    let mut out = Vec::with_capacity(count as usize);
    for (idx, maybe_act) in activates.slice().iter().enumerate() {
        let Some(act) = maybe_act else { continue };
        let friendly_name = get_allocated_mf_string(act, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
            .unwrap_or_else(|| format!("Camera {idx}"));
        let symbolic_link =
            get_allocated_mf_string(act, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK).unwrap_or_default();

        let (resolution, pixel_format) =
            probe_webcam_native_mode(act).unwrap_or_else(|| ("unknown".to_string(), "unknown".to_string()));

        out.push(WebcamDeviceInfo {
            device_index: u32::try_from(idx).unwrap_or(u32::MAX),
            friendly_name,
            symbolic_link,
            resolution,
            pixel_format,
            available: true,
        });
    }
    Ok(out)
}

pub(super) fn capture_webcam_frame_impl(device_index: u32) -> WinctlResult<RawVideoFrame> {
    let _com = ComApartmentGuard::init()?;
    let _mf = MediaFoundationGuard::startup()?;

    let mut attrs: Option<IMFAttributes> = None;
    // SAFETY: `attrs` is a valid stack out-pointer to receive a newly created `IMFAttributes` COM interface.
    unsafe { MFCreateAttributes(&raw mut attrs, 1) }.map_err(|e| map_win32_err(e, "MFCreateAttributes"))?;
    let attrs =
        attrs.ok_or_else(|| WinctlError::HardwareUnavailable("MFCreateAttributes returned null".to_string()))?;
    let src_type_key = MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE;
    let vidcap_guid = MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID;
    // SAFETY: `attrs` is a valid `IMFAttributes` interface and GUID pointers reference local copies.
    unsafe { attrs.SetGUID(&raw const src_type_key, &raw const vidcap_guid) }
        .map_err(|e| map_win32_err(e, "SetGUID(VIDCAP)"))?;

    let mut ptr: *mut Option<IMFActivate> = null_mut();
    let mut count = 0u32;
    // SAFETY: `attrs` specifies video capture enumeration; `ptr` and `count` are stack out-pointers freed by `OwnedActivateArray`.
    unsafe { MFEnumDeviceSources(&attrs, &raw mut ptr, &raw mut count) }
        .map_err(|e| map_win32_err(e, "MFEnumDeviceSources"))?;
    let activates = OwnedActivateArray { ptr, count };

    if count == 0 {
        return Err(WinctlError::HardwareUnavailable(
            "no Media Foundation video capture device is present".to_string(),
        ));
    }
    let act = activates
        .slice()
        .get(device_index as usize)
        .and_then(|o| o.as_ref())
        .ok_or_else(|| {
            WinctlError::HardwareUnavailable(format!(
                "webcam device index {device_index} out of range (found {count} device(s))"
            ))
        })?;

    // Declared before `source` and `reader` so COM interfaces drop first, then `ShutdownObject()` runs,
    // then `activates`, `_mf` (`MFShutdown`), and `_com` (`CoUninitialize`) tear down in reverse order (W07).
    let mut shutdown_guard = ActivateShutdownGuard::unarmed(act);
    // SAFETY: `act` is a valid `IMFActivate` interface; `ActivateObject` instantiates `IMFMediaSource`.
    let source: IMFMediaSource =
        unsafe { act.ActivateObject() }.map_err(|e| map_win32_err(e, "IMFActivate::ActivateObject"))?;
    shutdown_guard.arm();

    // SAFETY: `source` is an active `IMFMediaSource`; `shutdown_guard` guarantees `ShutdownObject()` if this fails.
    let reader: IMFSourceReader = unsafe { MFCreateSourceReaderFromMediaSource(&source, None) }
        .map_err(|e| map_win32_err(e, "MFCreateSourceReaderFromMediaSource"))?;

    // Request RGB24 output when supported; fall back to current native subtype.
    // SAFETY: `MFCreateMediaType` allocates an empty `IMFMediaType` COM object.
    if let Ok(req_type) = unsafe { MFCreateMediaType() } {
        let major_key = MF_MT_MAJOR_TYPE;
        let video_guid = MFMediaType_Video;
        let sub_key = MF_MT_SUBTYPE;
        let rgb24_guid = MFVideoFormat_RGB24;
        // SAFETY: Sets major type GUID on `req_type`.
        unsafe {
            let _ = req_type.SetGUID(&raw const major_key, &raw const video_guid);
        }
        // SAFETY: Sets RGB24 subtype GUID on `req_type`.
        unsafe {
            let _ = req_type.SetGUID(&raw const sub_key, &raw const rgb24_guid);
        }
        // SAFETY: Requests RGB24 media type negotiation on `reader`.
        unsafe {
            let _ = reader.SetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, None, &req_type);
        }
    }

    // SAFETY: Queries the active media type on the first video stream of `reader`.
    let cur_type: IMFMediaType = unsafe { reader.GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32) }
        .map_err(|e| map_win32_err(e, "IMFSourceReader::GetCurrentMediaType"))?;

    // SAFETY: Reads packed 64-bit `(width << 32) | height` frame size attribute from `cur_type`.
    let frame_size = unsafe { cur_type.GetUINT64(&MF_MT_FRAME_SIZE) }
        .map_err(|e| map_win32_err(e, "IMFAttributes::GetUINT64(MF_MT_FRAME_SIZE)"))?;
    let width = (frame_size >> 32) as u32;
    let height = (frame_size & 0xFFFF_FFFF) as u32;
    // SAFETY: Reads video subtype GUID attribute from `cur_type`.
    let subtype = unsafe { cur_type.GetGUID(&MF_MT_SUBTYPE) }
        .map_err(|e| map_win32_err(e, "IMFAttributes::GetGUID(MF_MT_SUBTYPE)"))?;

    let pixel_format = if subtype == MFVideoFormat_RGB24 {
        VideoPixelFormat::Rgb24
    } else if subtype == MFVideoFormat_RGB32 {
        VideoPixelFormat::Bgra32
    } else if subtype == MFVideoFormat_YUY2 {
        VideoPixelFormat::Yuy2
    } else if subtype == MFVideoFormat_NV12 {
        VideoPixelFormat::Nv12
    } else {
        return Err(WinctlError::HardwareUnavailable(format!(
            "webcam negotiated unsupported Media Foundation video subtype {:?}",
            subtype
        )));
    };

    let mut sample_opt: Option<IMFSample> = None;
    for _attempt in 0..12 {
        let mut flags = 0u32;
        let mut maybe_sample: Option<IMFSample> = None;
        // SAFETY: Synchronously reads next sample from first video stream into stack out-pointers `flags` and `maybe_sample`.
        unsafe {
            reader.ReadSample(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                0,
                None,
                Some(&raw mut flags),
                None,
                Some(&raw mut maybe_sample),
            )
        }
        .map_err(|e| map_win32_err(e, "IMFSourceReader::ReadSample"))?;
        if let Some(s) = maybe_sample {
            sample_opt = Some(s);
            break;
        }
    }

    let sample = sample_opt
        .ok_or_else(|| WinctlError::HardwareUnavailable("webcam did not produce a video sample frame".to_string()))?;
    // SAFETY: `sample` is a valid `IMFSample` COM object returned by `ReadSample`.
    let buffer: IMFMediaBuffer = unsafe { sample.ConvertToContiguousBuffer() }
        .map_err(|e| map_win32_err(e, "IMFSample::ConvertToContiguousBuffer"))?;

    let data = {
        let (buf_ptr, cur_len, _unlock_guard) = MediaBufferLockGuard::lock(&buffer)?;
        if !buf_ptr.is_null() && cur_len > 0 {
            // SAFETY: `MediaBufferLockGuard::lock` succeeded and guarantees `buf_ptr` is readable for `cur_len` bytes until `_unlock_guard` drops.
            unsafe { std::slice::from_raw_parts(buf_ptr, cur_len as usize) }.to_vec()
        } else {
            Vec::new()
        }
    };

    Ok(RawVideoFrame {
        width,
        height,
        pixel_format,
        data,
    })
}

fn get_allocated_mf_string(attrs: &IMFActivate, key: &GUID) -> Option<String> {
    let mut pwstr = PWSTR::null();
    let mut len = 0u32;
    // SAFETY: `pwstr` and `len` are stack out-pointers; allocated buffer is immediately wrapped in `OwnedCoTaskPwstr`.
    let ok = unsafe { attrs.GetAllocatedString(key, &raw mut pwstr, &raw mut len) }.is_ok();
    if ok {
        let guard = OwnedCoTaskPwstr(pwstr);
        let s = guard.to_string_lossy();
        if !s.is_empty() { Some(s) } else { None }
    } else {
        None
    }
}

fn probe_webcam_native_mode(act: &IMFActivate) -> Option<(String, String)> {
    let mut shutdown_guard = ActivateShutdownGuard::unarmed(act);
    // SAFETY: `act` is a valid `IMFActivate` interface; `shutdown_guard` ensures `ShutdownObject()` on any early `?`.
    let source: IMFMediaSource = unsafe { act.ActivateObject() }.ok()?;
    shutdown_guard.arm();
    // SAFETY: `source` is a valid `IMFMediaSource` interface.
    let reader: IMFSourceReader = unsafe { MFCreateSourceReaderFromMediaSource(&source, None) }.ok()?;
    // SAFETY: Queries native media type slot 0 of the first video stream on `reader`.
    let mtype: IMFMediaType =
        unsafe { reader.GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, 0) }.ok()?;
    // SAFETY: Reads packed 64-bit frame dimensions from `mtype`.
    let frame_size = unsafe { mtype.GetUINT64(&MF_MT_FRAME_SIZE) }.ok()?;
    let w = (frame_size >> 32) as u32;
    let h = (frame_size & 0xFFFF_FFFF) as u32;
    // SAFETY: Reads video subtype GUID from `mtype`.
    let subtype = unsafe { mtype.GetGUID(&MF_MT_SUBTYPE) }.ok()?;
    let fmt_label = if subtype == MFVideoFormat_RGB24 {
        "RGB24"
    } else if subtype == MFVideoFormat_RGB32 {
        "BGRA32"
    } else if subtype == MFVideoFormat_YUY2 {
        "YUY2"
    } else if subtype == MFVideoFormat_NV12 {
        "NV12"
    } else {
        "MJPG/Other"
    };
    Some((format!("{w}x{h}"), fmt_label.to_string()))
}

pub(super) fn enumerate_gdi_font_families() -> BTreeSet<String> {
    // SAFETY: GDI `FONTENUMPROCW` callback invoked synchronously by `EnumFontFamiliesExW` with `lparam` pointing to `gdi_families`.
    unsafe extern "system" fn font_enum_cb(
        lpelfe: *const LOGFONTW,
        _lpntme: *const TEXTMETRICW,
        _font_type: u32,
        lparam: LPARAM,
    ) -> i32 {
        if !lpelfe.is_null() && lparam.0 != 0 {
            // SAFETY: `lparam.0` points to `gdi_families` on the caller's stack frame and is accessed synchronously.
            let families = unsafe { &mut *(lparam.0 as *mut BTreeSet<String>) };
            // SAFETY: `lpelfe` was checked non-null and is provided by GDI for the duration of this callback.
            let face = unsafe { &(*lpelfe).lfFaceName };
            let len = face.iter().position(|&c| c == 0).unwrap_or(face.len());
            let name = String::from_utf16_lossy(&face[..len]);
            if !name.is_empty() {
                families.insert(name);
            }
        }
        1
    }

    let mut gdi_families: BTreeSet<String> = BTreeSet::new();
    // SAFETY: Acquires screen device context (`hwnd = None`), released on drop by `OwnedScreenDc`.
    let hdc = unsafe { GetDC(None) };
    if !hdc.is_invalid() {
        let _dc_guard = OwnedScreenDc(None, hdc);
        // SAFETY: `LOGFONTW` is a plain-old-data C struct valid when all-zero initialized.
        let mut lf: LOGFONTW = unsafe { zeroed() };
        lf.lfCharSet = DEFAULT_CHARSET;
        // SAFETY: `hdc` and `lf` are valid and `gdi_families` outlives the synchronous `EnumFontFamiliesExW` call.
        unsafe {
            let _ = EnumFontFamiliesExW(
                hdc,
                &raw const lf,
                Some(font_enum_cb),
                LPARAM((&raw mut gdi_families) as isize),
                0,
            );
        }
    }
    gdi_families
}

pub(super) fn expand_percent_env_vars_with<F>(input: &str, lookup: F) -> String
where
    F: Fn(&str) -> Option<String>,
{
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 1..];
        if let Some(end) = after_open.find('%') {
            let var_name = &after_open[..end];
            if !var_name.is_empty()
                && let Some(val) = lookup(var_name)
            {
                out.push_str(&val);
            } else {
                out.push('%');
                out.push_str(var_name);
                out.push('%');
            }
            rest = &after_open[end + 1..];
        } else {
            out.push('%');
            rest = after_open;
        }
    }
    out.push_str(rest);
    out
}

fn expand_percent_env_vars(input: &str) -> String {
    expand_percent_env_vars_with(input, |name| {
        std::env::vars().find_map(|(k, v)| k.eq_ignore_ascii_case(name).then_some(v))
    })
}

fn scan_fonts_registry_hive(
    hive: HKEY,
    ignore_missing: bool,
    fonts_dir: &Path,
    local_fonts_dir: Option<&Path>,
    seen_paths: &mut HashSet<String>,
    entries: &mut Vec<InstalledFontEntry>,
) -> WinctlResult<()> {
    let mut hkey = HKEY::default();
    let subkey = HSTRING::from(FONTS_REG_KEY);
    // SAFETY: Opens `FONTS_REG_KEY` with read-only `KEY_READ` rights into stack `hkey`, closed by `OwnedHKey`.
    let status = unsafe { RegOpenKeyExW(hive, &subkey, None, KEY_READ, &raw mut hkey) };
    if status != ERROR_SUCCESS {
        if ignore_missing && (status == ERROR_FILE_NOT_FOUND || status == ERROR_NOT_FOUND) {
            return Ok(());
        }
        return Err(map_win32_status(status.0, "RegOpenKeyExW(Fonts)"));
    }
    let _key_guard = OwnedHKey(hkey);

    let mut reg_values: Vec<(String, PathBuf)> = Vec::new();
    let mut idx = 0u32;
    loop {
        let mut name_buf = [0u16; 512];
        let mut name_len = u32::try_from(name_buf.len()).unwrap_or(u32::MAX);
        let mut val_type = 0u32;
        let mut data_buf = [0u8; 1024];
        let mut data_len = u32::try_from(data_buf.len()).unwrap_or(u32::MAX);

        // SAFETY: `hkey` is open and `name_buf`/`data_buf` capacities match `name_len` (UTF-16 units) and `data_len` (bytes).
        let rc = unsafe {
            RegEnumValueW(
                hkey,
                idx,
                Some(PWSTR(name_buf.as_mut_ptr())),
                &raw mut name_len,
                None,
                Some(&raw mut val_type),
                Some(data_buf.as_mut_ptr()),
                Some(&raw mut data_len),
            )
        };
        if rc == ERROR_NO_MORE_ITEMS {
            break;
        }
        idx += 1;
        if rc != ERROR_SUCCESS {
            continue;
        }
        if val_type != REG_SZ.0 && val_type != REG_EXPAND_SZ.0 {
            continue;
        }

        let reg_name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
        let data_units: Vec<u16> = data_buf[..data_len as usize]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        let raw_file = decode_utf16_nul_terminated(&data_units);
        if raw_file.is_empty() {
            continue;
        }
        let expanded_file = if val_type == REG_EXPAND_SZ.0 {
            expand_percent_env_vars(&raw_file)
        } else {
            raw_file
        };

        let resolved_path = {
            let p = PathBuf::from(&expanded_file);
            if p.is_absolute() {
                p
            } else {
                let sys_candidate = fonts_dir.join(&expanded_file);
                if sys_candidate.exists() {
                    sys_candidate
                } else if let Some(local_dir) = local_fonts_dir {
                    let local_candidate = local_dir.join(&expanded_file);
                    if local_candidate.exists() {
                        local_candidate
                    } else {
                        sys_candidate
                    }
                } else {
                    sys_candidate
                }
            }
        };

        reg_values.push((reg_name, resolved_path));
    }

    reg_values.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    for (reg_name, resolved_path) in reg_values {
        let dedup_key = resolved_path.display().to_string().to_ascii_lowercase();
        if !seen_paths.insert(dedup_key) {
            continue;
        }

        if let Ok(parsed_entries) = font_entries_from_file(&resolved_path) {
            entries.extend(parsed_entries);
        } else {
            entries.push(InstalledFontEntry {
                family: reg_name.clone(),
                subfamily: String::new(),
                full_name: reg_name,
                postscript_name: String::new(),
                font_format: "RegistryFont".to_string(),
                weight_class: 400,
                width_class: 5,
                fs_type: 0,
                panose: String::new(),
                version: String::new(),
                source_path: resolved_path.display().to_string(),
                face_index: 0,
            });
        }
    }

    Ok(())
}

pub(super) fn merge_gdi_font_families(entries: &mut Vec<InstalledFontEntry>, gdi_families: &BTreeSet<String>) {
    let mut represented: HashSet<String> = entries
        .iter()
        .filter_map(|e| {
            let trimmed = e.family.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_ascii_lowercase())
            }
        })
        .collect();

    for family in gdi_families {
        let trimmed = family.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if represented.insert(lower) {
            entries.push(InstalledFontEntry {
                family: trimmed.to_string(),
                subfamily: String::new(),
                full_name: trimmed.to_string(),
                postscript_name: String::new(),
                font_format: "GdiFamily".to_string(),
                weight_class: 400,
                width_class: 5,
                fs_type: 0,
                panose: String::new(),
                version: String::new(),
                source_path: String::new(),
                face_index: 0,
            });
        }
    }
}
