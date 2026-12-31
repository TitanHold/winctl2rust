use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::null_mut;
use std::time::Duration;

use winctl2rust_core::{WinctlError, WinctlResult};
use windows::Win32::Foundation::{
    CloseHandle, E_ACCESSDENIED, E_INVALIDARG, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_INVALID_PARAMETER,
    ERROR_NOT_FOUND, ERROR_PRIVILEGE_NOT_HELD, GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, RPC_E_CHANGED_MODE,
    WPARAM,
};
use windows::Win32::Graphics::Gdi::{HDC, ReleaseDC};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFMediaBuffer, MF_VERSION, MFSTARTUP_NOSOCKET, MFShutdown, MFStartup,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize};
use windows::Win32::System::DataExchange::{CloseClipboard, OpenClipboard, RemoveClipboardFormatListener};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock, MEM_RELEASE, VirtualFreeEx};
use windows::Win32::System::Registry::{HKEY, RegCloseKey};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_MESSAGE, RegisterClassExW, WNDCLASSEXW,
};
use windows::core::{PWSTR, w};

pub(super) struct OwnedHandle(pub(super) HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is an owned, non-invalid Win32 handle that is closed once on drop.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

pub(super) struct OwnedVirtualAlloc {
    pub(super) process: HANDLE,
    pub(super) addr: *mut c_void,
}

impl OwnedVirtualAlloc {
    /// Disarms automatic `VirtualFreeEx` on drop.
    ///
    /// Called when `SendMessageTimeoutW` times out (`ERROR_TIMEOUT`) so a hung
    /// target GUI thread cannot later dereference freed remote memory.
    pub(super) fn disarm(&mut self) {
        self.addr = null_mut();
    }
}

impl Drop for OwnedVirtualAlloc {
    fn drop(&mut self) {
        if !self.addr.is_null() {
            // SAFETY: `self.addr` was allocated in `self.process` via `VirtualAllocEx` and has not been disarmed.
            unsafe {
                let _ = VirtualFreeEx(self.process, self.addr, 0, MEM_RELEASE);
            }
        }
    }
}

pub(super) struct OwnedClipboard {
    _probe_hwnd: Option<OwnedHwnd>,
}

impl OwnedClipboard {
    pub(super) fn open(hwnd: Option<HWND>) -> WinctlResult<Self> {
        let mut probe_hwnd: Option<OwnedHwnd> = None;
        let mut last_err = None;
        for attempt in 0..6 {
            if attempt == 1 && hwnd.is_none() {
                probe_hwnd = create_ephemeral_probe_hwnd();
            }
            let target_hwnd = hwnd.or_else(|| probe_hwnd.as_ref().map(|h| h.0));
            // SAFETY: `target_hwnd` is either `None` or a valid window handle owned by this thread.
            let open_res = unsafe { OpenClipboard(target_hwnd) };
            match open_res {
                Ok(()) => {
                    return Ok(Self {
                        _probe_hwnd: probe_hwnd,
                    });
                }
                Err(e) => {
                    last_err = Some(e);
                    if attempt < 5 {
                        std::thread::sleep(Duration::from_millis(15));
                    }
                }
            }
        }
        Err(map_win32_err(
            last_err.expect("at least one OpenClipboard attempt"),
            "OpenClipboard",
        ))
    }
}

impl Drop for OwnedClipboard {
    fn drop(&mut self) {
        // SAFETY: `OwnedClipboard` is only constructed after `OpenClipboard` succeeds on the current thread.
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

pub(super) struct OwnedGlobalLock {
    pub(super) hmem: HGLOBAL,
    pub(super) ptr: *const c_void,
}

impl OwnedGlobalLock {
    pub(super) fn lock(hmem: HGLOBAL) -> WinctlResult<Self> {
        // SAFETY: `hmem` is a valid global memory handle obtained from `GlobalAlloc` or `GetClipboardData`.
        let ptr = unsafe { GlobalLock(hmem) };
        if ptr.is_null() {
            return Err(last_win32_err("GlobalLock"));
        }
        Ok(Self { hmem, ptr })
    }
}

impl Drop for OwnedGlobalLock {
    fn drop(&mut self) {
        // SAFETY: `self.hmem` was locked by `GlobalLock` in `OwnedGlobalLock::lock` and is unlocked once on drop.
        unsafe {
            let _ = GlobalUnlock(self.hmem);
        }
    }
}

pub(super) struct OwnedGlobalAlloc(pub(super) Option<HGLOBAL>);

impl OwnedGlobalAlloc {
    pub(super) fn disarm(&mut self) -> Option<HGLOBAL> {
        self.0.take()
    }
}

impl Drop for OwnedGlobalAlloc {
    fn drop(&mut self) {
        if let Some(h) = self.0 {
            // SAFETY: `h` was allocated via `GlobalAlloc` and ownership was not transferred via `SetClipboardData`.
            unsafe {
                let _ = GlobalFree(Some(h));
            }
        }
    }
}

pub(super) struct OwnedHKey(pub(super) HKEY);

impl Drop for OwnedHKey {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is an opened registry key handle returned by `RegOpenKeyExW`.
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

pub(super) struct OwnedScreenDc(pub(super) Option<HWND>, pub(super) HDC);

impl Drop for OwnedScreenDc {
    fn drop(&mut self) {
        if !self.1.is_invalid() {
            // SAFETY: `self.1` was acquired from `GetDC(self.0)` and must be released with `ReleaseDC`.
            unsafe {
                let _ = ReleaseDC(self.0, self.1);
            }
        }
    }
}

pub(super) struct OwnedHwnd(pub(super) HWND);

impl Drop for OwnedHwnd {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` is an owned window created on this thread via `CreateWindowExW`.
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }
}

pub(super) struct OwnedClipboardListener(pub(super) HWND);

impl Drop for OwnedClipboardListener {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` was registered via `AddClipboardFormatListener` and remains valid until `_hwnd_guard` drops.
            unsafe {
                let _ = RemoveClipboardFormatListener(self.0);
            }
        }
    }
}

pub(super) struct ComApartmentGuard {
    should_uninit: bool,
}

impl ComApartmentGuard {
    pub(super) fn init() -> WinctlResult<Self> {
        // SAFETY: `CoInitializeEx` is safe to invoke on the current thread with `COINIT_MULTITHREADED`.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self { should_uninit: true })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self { should_uninit: false })
        } else {
            Err(WinctlError::win32(hr.0 as u32, "CoInitializeEx"))
        }
    }
}

impl Drop for ComApartmentGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Balanced with a successful `CoInitializeEx` call on the same thread.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

pub(super) struct MediaFoundationGuard {
    started: bool,
}

impl MediaFoundationGuard {
    pub(super) fn startup() -> WinctlResult<Self> {
        // SAFETY: `MFStartup` initializes Media Foundation reference-counted state for this process.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.map_err(|e| map_win32_err(e, "MFStartup"))?;
        Ok(Self { started: true })
    }
}

impl Drop for MediaFoundationGuard {
    fn drop(&mut self) {
        if self.started {
            // SAFETY: Balanced with a successful `MFStartup` call in `MediaFoundationGuard::startup`.
            unsafe {
                let _ = MFShutdown();
            }
        }
    }
}

pub(super) trait ActivateShutdown {
    fn shutdown_object(&self);
}

impl ActivateShutdown for IMFActivate {
    fn shutdown_object(&self) {
        // SAFETY: `self` is a valid `IMFActivate` COM interface whose activated media source is being shut down.
        let _ = unsafe { self.ShutdownObject() };
    }
}

/// RAII guard ensuring `IMFActivate::ShutdownObject()` is always called after
/// `ActivateObject()` succeeds, even when intermediate Media Foundation calls
/// return early with `?` or `Err(...)` (Audit item W07).
pub(super) struct ActivateShutdownGuard<'a, T: ActivateShutdown> {
    activate: &'a T,
    armed: bool,
}

impl<'a, T: ActivateShutdown> ActivateShutdownGuard<'a, T> {
    pub(super) fn unarmed(activate: &'a T) -> Self {
        Self { activate, armed: false }
    }

    pub(super) fn arm(&mut self) {
        self.armed = true;
    }
}

impl<T: ActivateShutdown> Drop for ActivateShutdownGuard<'_, T> {
    fn drop(&mut self) {
        if self.armed {
            self.activate.shutdown_object();
        }
    }
}

pub(super) struct MediaBufferLockGuard<'a> {
    buffer: &'a IMFMediaBuffer,
}

impl<'a> MediaBufferLockGuard<'a> {
    pub(super) fn lock(buffer: &'a IMFMediaBuffer) -> WinctlResult<(*mut u8, u32, Self)> {
        let mut buf_ptr: *mut u8 = null_mut();
        let mut cur_len = 0u32;
        // SAFETY: `buffer` is a valid `IMFMediaBuffer` COM interface and out-pointers point to stack locals.
        unsafe { buffer.Lock(&raw mut buf_ptr, None, Some(&raw mut cur_len)) }
            .map_err(|e| map_win32_err(e, "IMFMediaBuffer::Lock"))?;
        Ok((buf_ptr, cur_len, Self { buffer }))
    }
}

impl Drop for MediaBufferLockGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: Balanced with a successful `IMFMediaBuffer::Lock` call in `MediaBufferLockGuard::lock`.
        let _ = unsafe { self.buffer.Unlock() };
    }
}

pub(super) struct OwnedCoTaskPwstr(pub(super) PWSTR);

impl OwnedCoTaskPwstr {
    pub(super) fn to_string_lossy(&self) -> String {
        if self.0.is_null() {
            return String::new();
        }
        // SAFETY: Non-null `PWSTR` returned by Media Foundation `GetAllocatedString` is NUL-terminated UTF-16.
        unsafe { self.0.to_string().unwrap_or_default() }
    }
}

impl Drop for OwnedCoTaskPwstr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated with `CoTaskMemAlloc` by COM/Media Foundation and is freed once.
            unsafe {
                CoTaskMemFree(Some(self.0.0.cast::<c_void>()));
            }
        }
    }
}

pub(super) struct OwnedActivateArray {
    pub(super) ptr: *mut Option<IMFActivate>,
    pub(super) count: u32,
}

impl OwnedActivateArray {
    pub(super) fn slice(&self) -> &[Option<IMFActivate>] {
        if self.ptr.is_null() || self.count == 0 {
            &[]
        } else {
            // SAFETY: `MFEnumDeviceSources` initialized `self.count` contiguous `Option<IMFActivate>` elements at `self.ptr`.
            unsafe { std::slice::from_raw_parts(self.ptr, self.count as usize) }
        }
    }
}

impl Drop for OwnedActivateArray {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            for idx in 0..self.count as usize {
                // SAFETY: `self.ptr.add(idx)` points to a valid `Option<IMFActivate>` inside the `CoTaskMemAlloc` array.
                let elem_ptr = unsafe { self.ptr.add(idx) };
                // SAFETY: Each element is dropped once before freeing the array.
                unsafe {
                    std::ptr::drop_in_place(elem_ptr);
                }
            }
            // SAFETY: All elements were dropped and `self.ptr` was allocated with `CoTaskMemAlloc`.
            unsafe {
                CoTaskMemFree(Some(self.ptr.cast::<c_void>()));
            }
        }
    }
}

pub(super) fn map_win32_err(err: windows::core::Error, context: &str) -> WinctlError {
    let hr = err.code();
    let code = hr.0 as u32;
    let win32_code = code & 0xFFFF;
    if hr == E_ACCESSDENIED || win32_code == ERROR_ACCESS_DENIED.0 || win32_code == ERROR_PRIVILEGE_NOT_HELD.0 {
        return WinctlError::PermissionDenied(format!("{context}: {} (code {win32_code})", err.message()));
    }
    if win32_code == ERROR_NOT_FOUND.0 || win32_code == ERROR_FILE_NOT_FOUND.0 {
        return WinctlError::HardwareUnavailable(format!("{context}: {} (code {win32_code})", err.message()));
    }
    if hr == E_INVALIDARG || win32_code == ERROR_INVALID_PARAMETER.0 {
        return WinctlError::InvalidInput(format!("{context}: {} (code {win32_code})", err.message()));
    }
    WinctlError::win32(code, format!("{context}: {}", err.message()))
}

pub(super) fn last_win32_err(context: &str) -> WinctlError {
    map_win32_err(windows::core::Error::from_thread(), context)
}

pub(super) fn map_win32_status(code: u32, context: &str) -> WinctlError {
    if code == ERROR_ACCESS_DENIED.0 || code == ERROR_PRIVILEGE_NOT_HELD.0 {
        return WinctlError::PermissionDenied(format!("{context} (win32 {code})"));
    }
    if code == ERROR_NOT_FOUND.0 || code == ERROR_FILE_NOT_FOUND.0 {
        return WinctlError::HardwareUnavailable(format!("{context} (win32 {code})"));
    }
    WinctlError::win32(code, context)
}

// SAFETY: Standard Win32 `WNDPROC` callback signature forwarding all messages to `DefWindowProcW`.
pub(super) unsafe extern "system" fn clipboard_listener_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: `hwnd`, `msg`, `wparam`, and `lparam` are supplied directly by the OS window dispatcher.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

pub(super) fn create_ephemeral_probe_hwnd() -> Option<OwnedHwnd> {
    // SAFETY: Passing `None` queries the base `HMODULE` of the current executable.
    let hinst = unsafe { GetModuleHandleW(None) }.ok()?;
    let class_name = w!("WinctlClipboardListenerClass");
    let wc = WNDCLASSEXW {
        cbSize: u32::try_from(size_of::<WNDCLASSEXW>()).unwrap_or(u32::MAX),
        lpfnWndProc: Some(clipboard_listener_wndproc),
        hInstance: hinst.into(),
        lpszClassName: class_name,
        ..Default::default()
    };
    // SAFETY: `wc` is fully initialized with valid `cbSize`, `lpfnWndProc`, `hInstance`, and static UTF-16 class name.
    let _ = unsafe { RegisterClassExW(&raw const wc) };
    // SAFETY: Creates a message-only (`HWND_MESSAGE`) window using the registered class on the current module instance.
    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            class_name,
            w!("WinctlDesktopProbe"),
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
    .ok()?;
    Some(OwnedHwnd(hwnd))
}
