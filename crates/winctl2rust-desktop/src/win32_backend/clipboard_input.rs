use std::mem::size_of;
use std::path::PathBuf;
use std::ptr::copy_nonoverlapping;
use std::time::{Duration, Instant};

use winctl2rust_core::{WinctlError, WinctlResult};
use windows::Win32::Foundation::{HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, EmptyClipboard, EnumClipboardFormats, GetClipboardData, GetClipboardFormatNameW,
    SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalSize};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyNameTextW, GetKeyboardState, HOT_KEY_MODIFIERS, MAPVK_VK_TO_VSC, MapVirtualKeyW,
    RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DispatchMessageW, HWND_MESSAGE, MSG, PM_REMOVE, PeekMessageW, RegisterClassExW, TranslateMessage,
    WM_CLIPBOARDUPDATE, WNDCLASSEXW,
};
use windows::core::w;

use super::guards::{
    OwnedClipboard, OwnedClipboardListener, OwnedGlobalAlloc, OwnedGlobalLock, OwnedHwnd, clipboard_listener_wndproc,
    map_win32_err,
};
use crate::backend::{ClipboardControlResult, ClipboardFormatEntry, HotkeyEntry, HotkeyProbeResult, KeyStateEntry};
use crate::clipboard::build_clipboard_entry;
use crate::hotkeys::{common_hotkey_probe_candidates, format_probe_hotkey, scan_lnk_hotkeys_in_dir};
use crate::keys::{is_extended_vk, vk_canonical_name};

pub(super) fn inspect_clipboard_impl() -> WinctlResult<Vec<ClipboardFormatEntry>> {
    let _clip = match OwnedClipboard::open(None) {
        Ok(guard) => guard,
        Err(WinctlError::PermissionDenied(_)) => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut entries = Vec::new();
    let mut fmt = 0u32;
    loop {
        // SAFETY: Clipboard is currently open on this thread via `_clip`.
        fmt = unsafe { EnumClipboardFormats(fmt) };
        if fmt == 0 {
            break;
        }
        let registered_name = if fmt >= 0xC000 {
            let mut name_buf = [0u16; 256];
            // SAFETY: `name_buf` is a writable UTF-16 slice of 256 elements.
            let copied = unsafe { GetClipboardFormatNameW(fmt, &mut name_buf) };
            if copied > 0 {
                Some(String::from_utf16_lossy(&name_buf[..copied as usize]))
            } else {
                None
            }
        } else {
            None
        };

        const MAX_CLIPBOARD_INSPECT_BYTES: usize = 16 * 1024 * 1024;

        /// Returns `true` only for clipboard formats backed by `HGLOBAL` memory objects (excluding
        /// GDI handles like `CF_BITMAP`, `CF_PALETTE`, `CF_ENHMETAFILE`, `CF_METAFILEPICT`, display
        /// formats, and private/GDI ranges where calling `GlobalSize`/`GlobalLock` is UB).
        fn is_hglobal_clipboard_format(fmt: u32) -> bool {
            // Reject GDI / owner-display / private-object ranges (0x0080..=0x008F, 0x0200..=0x03FF)
            !(matches!(fmt, 2 | 3 | 9 | 14 | 0x0080 | 0x0082 | 0x0083 | 0x008E) || (0x0200..=0x03FF).contains(&fmt))
        }

        let raw_bytes = if is_hglobal_clipboard_format(fmt) {
            // SAFETY: Clipboard is open on this thread and `fmt` is an `HGLOBAL`-backed format; handle is owned by the clipboard and only read while locked.
            match unsafe { GetClipboardData(fmt) } {
                Ok(handle) if !handle.is_invalid() => {
                    let hmem = HGLOBAL(handle.0);
                    // SAFETY: Queries byte size of clipboard `HGLOBAL` block while clipboard lock is held.
                    let size = unsafe { GlobalSize(hmem) };
                    let copy_len = size.min(MAX_CLIPBOARD_INSPECT_BYTES);
                    if copy_len > 0 {
                        if let Ok(lock) = OwnedGlobalLock::lock(hmem) {
                            let mut bytes = vec![0u8; copy_len];
                            // SAFETY: `lock.ptr` points to at least `size >= copy_len` readable bytes and `bytes` is a freshly allocated disjoint buffer of length `copy_len`.
                            unsafe {
                                copy_nonoverlapping(lock.ptr.cast::<u8>(), bytes.as_mut_ptr(), copy_len);
                            }
                            bytes
                        } else {
                            Vec::new()
                        }
                    } else {
                        Vec::new()
                    }
                }
                _ => Vec::new(),
            }
        } else {
            Vec::new()
        };

        entries.push(build_clipboard_entry(fmt, registered_name, raw_bytes));
    }
    Ok(entries)
}

pub(super) fn clear_clipboard_impl() -> WinctlResult<ClipboardControlResult> {
    let _clip = OwnedClipboard::open(None)?;
    // SAFETY: Clipboard is open on the current thread via `_clip`.
    unsafe { EmptyClipboard() }.map_err(|e| map_win32_err(e, "EmptyClipboard"))?;
    Ok(ClipboardControlResult {
        operation: "clear".to_string(),
        format_id: None,
        size_bytes: 0,
        message: "Cleared Windows clipboard".to_string(),
    })
}

pub(super) fn set_clipboard_formats_impl(formats: &[(u32, Vec<u8>)]) -> WinctlResult<ClipboardControlResult> {
    if formats.is_empty() {
        return clear_clipboard_impl();
    }
    let _clip = OwnedClipboard::open(None)?;
    // SAFETY: Clipboard is open on the current thread via `_clip`.
    unsafe { EmptyClipboard() }.map_err(|e| map_win32_err(e, "EmptyClipboard"))?;
    let mut total_bytes = 0u64;
    for (format_id, payload) in formats {
        let alloc_size = payload.len().max(1);
        // SAFETY: Allocates `alloc_size` moveable global heap bytes required by `SetClipboardData`.
        let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE, alloc_size) }.map_err(|e| map_win32_err(e, "GlobalAlloc"))?;
        let mut alloc_guard = OwnedGlobalAlloc(Some(hmem));
        {
            let lock = OwnedGlobalLock::lock(hmem)?;
            if !payload.is_empty() {
                // SAFETY: `lock.ptr` points to `alloc_size >= payload.len()` exclusively owned bytes and `payload` is disjoint.
                unsafe {
                    copy_nonoverlapping(payload.as_ptr(), lock.ptr.cast_mut().cast::<u8>(), payload.len());
                }
            }
        }
        // SAFETY: Clipboard is open, `hmem` is unlocked, and ownership transfers to the OS upon `Ok`.
        unsafe { SetClipboardData(*format_id, Some(HANDLE(hmem.0))) }
            .map_err(|e| map_win32_err(e, "SetClipboardData"))?;
        let _ = alloc_guard.disarm(); // OS owns HGLOBAL after SetClipboardData succeeds
        total_bytes += payload.len() as u64;
    }

    Ok(ClipboardControlResult {
        operation: if formats.len() == 1 {
            "set_payload".to_string()
        } else {
            "set_formats".to_string()
        },
        format_id: formats.first().map(|(id, _)| *id),
        size_bytes: total_bytes,
        message: format!(
            "Placed {} bytes across {} format(s) on clipboard",
            total_bytes,
            formats.len()
        ),
    })
}

pub(super) fn monitor_clipboard_update_impl(timeout_ms: u32) -> WinctlResult<Option<ClipboardFormatEntry>> {
    // SAFETY: Queries current executable module handle.
    let hinst = unsafe { GetModuleHandleW(None) }.map_err(|e| map_win32_err(e, "GetModuleHandleW"))?;
    let class_name = w!("WinctlClipboardListenerClass");
    let wc = WNDCLASSEXW {
        cbSize: u32::try_from(size_of::<WNDCLASSEXW>()).unwrap_or(u32::MAX),
        lpfnWndProc: Some(clipboard_listener_wndproc),
        hInstance: hinst.into(),
        lpszClassName: class_name,
        ..Default::default()
    };
    // SAFETY: `wc` is a properly initialized `WNDCLASSEXW` structure.
    let _ = unsafe { RegisterClassExW(&raw const wc) };

    // SAFETY: Creates a message-only window (`HWND_MESSAGE`) owned by this thread.
    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            class_name,
            w!("WinctlClipHistListener"),
            Default::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinst.into()),
            None,
        )
    }
    .map_err(|e| map_win32_err(e, "CreateWindowExW(HWND_MESSAGE)"))?;
    let _hwnd_guard = OwnedHwnd(hwnd);

    // SAFETY: `hwnd` is a valid window created on this thread; `_listener_guard` removes the listener before `_hwnd_guard` destroys `hwnd`.
    unsafe { AddClipboardFormatListener(hwnd) }.map_err(|e| map_win32_err(e, "AddClipboardFormatListener"))?;
    let _listener_guard = OwnedClipboardListener(hwnd);

    let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
    let mut msg = MSG::default();
    let mut saw_update = false;
    while Instant::now() < deadline {
        // SAFETY: Polls thread message queue for `hwnd` with stack `MSG` out-pointer.
        let has_msg = unsafe { PeekMessageW(&raw mut msg, Some(hwnd), 0, 0, PM_REMOVE) }.as_bool();
        if has_msg {
            if msg.message == WM_CLIPBOARDUPDATE {
                saw_update = true;
                break;
            }
            // SAFETY: `msg` was just dequeued by `PeekMessageW` on the current thread.
            unsafe {
                let _ = TranslateMessage(&raw const msg);
            }
            // SAFETY: `msg` was just translated by `TranslateMessage` on the current thread.
            unsafe {
                DispatchMessageW(&raw const msg);
            }
        } else {
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    if saw_update || timeout_ms == 0 {
        let entries = inspect_clipboard_impl()?;
        Ok(entries.into_iter().next())
    } else {
        Ok(None)
    }
}

pub(super) fn probe_hotkeys_impl() -> WinctlResult<Vec<HotkeyEntry>> {
    let mut results = Vec::new();
    for (idx, (mods, vk)) in common_hotkey_probe_candidates().into_iter().enumerate() {
        let id = i32::try_from(idx).unwrap_or(0) + 0x4100;
        // SAFETY: Non-invasively probes global hotkey availability on the current thread queue (`hwnd = None`).
        let probe = unsafe { RegisterHotKey(None, id, HOT_KEY_MODIFIERS(mods), vk) };
        match probe {
            Ok(()) => {
                // SAFETY: Immediately unregisters the hotkey `id` just registered on the current thread.
                unsafe {
                    let _ = UnregisterHotKey(None, id);
                }
            }
            Err(_) => {
                let (hotkey, modifiers) = format_probe_hotkey(mods, vk);
                results.push(HotkeyEntry {
                    source: "RegisterHotKeyProbe".to_string(),
                    hotkey,
                    modifiers,
                    vk_code: vk,
                    status: "Registered".to_string(),
                    owner_hint: "Registered globally by another thread or shell".to_string(),
                    lnk_path: String::new(),
                });
            }
        }
    }

    // Scan standard Desktop and Start Menu folders for [MS-SHLLINK] .lnk wHotKey bindings
    let mut dirs_to_scan: Vec<PathBuf> = Vec::new();
    if let Some(desktop) = dirs::desktop_dir() {
        dirs_to_scan.push(desktop);
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        dirs_to_scan.push(PathBuf::from(appdata).join("Microsoft\\Windows\\Start Menu\\Programs"));
    }
    if let Ok(progdata) = std::env::var("ProgramData") {
        dirs_to_scan.push(PathBuf::from(progdata).join("Microsoft\\Windows\\Start Menu\\Programs"));
    }
    for dir in dirs_to_scan {
        if dir.exists() {
            results.extend(scan_lnk_hotkeys_in_dir(&dir, 4));
        }
    }
    Ok(results)
}

pub(super) fn probe_single_hotkey_impl(modifiers: u32, vk_code: u32) -> WinctlResult<HotkeyProbeResult> {
    let id = 0x5200;
    // SAFETY: Temporarily registers `(modifiers, vk_code)` on the current thread to test availability.
    let res = unsafe { RegisterHotKey(None, id, HOT_KEY_MODIFIERS(modifiers), vk_code) };
    match res {
        Ok(()) => {
            // SAFETY: Immediately unregisters `id` on the same thread.
            unsafe {
                let _ = UnregisterHotKey(None, id);
            }
            Ok(HotkeyProbeResult {
                vk_code,
                modifiers,
                available: true,
                status: "Available".to_string(),
            })
        }
        Err(_) => Ok(HotkeyProbeResult {
            vk_code,
            modifiers,
            available: false,
            status: "InUse".to_string(),
        }),
    }
}

pub(super) fn query_keyboard_state_impl() -> WinctlResult<Vec<KeyStateEntry>> {
    let mut key_state = [0u8; 256];
    // SAFETY: `key_state` is a fixed 256-byte buffer as required by `GetKeyboardState`.
    unsafe { GetKeyboardState(&mut key_state) }.map_err(|e| map_win32_err(e, "GetKeyboardState"))?;

    let mut entries = Vec::with_capacity(254);
    for vk in 1u8..=0xFEu8 {
        let state_byte = key_state[vk as usize];
        // SAFETY: Read-only query of asynchronous key state for virtual-key code `vk`.
        let async_state = unsafe { GetAsyncKeyState(i32::from(vk)) };
        let pressed = (state_byte & 0x80) != 0 || (async_state as u16 & 0x8000) != 0;
        let toggled = (state_byte & 0x01) != 0;
        // SAFETY: Pure translation from virtual-key code `vk` to hardware scan code.
        let scan_code = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC) };
        let extended = is_extended_vk(vk);

        let key_label = if scan_code != 0 {
            let lparam = ((scan_code as i32) << 16) | if extended { 1 << 24 } else { 0 };
            let mut name_buf = [0u16; 64];
            // SAFETY: `name_buf` is a writable UTF-16 slice of 64 code units.
            let copied = unsafe { GetKeyNameTextW(lparam, &mut name_buf) };
            if copied > 0 {
                String::from_utf16_lossy(&name_buf[..copied as usize])
            } else {
                vk_canonical_name(vk)
            }
        } else {
            vk_canonical_name(vk)
        };

        entries.push(KeyStateEntry {
            vk_code: vk,
            vk_name: vk_canonical_name(vk),
            scan_code,
            key_label,
            pressed,
            toggled,
            extended,
        });
    }
    Ok(entries)
}
