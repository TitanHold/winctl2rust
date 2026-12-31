use std::collections::HashSet;
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::path::PathBuf;
use std::ptr::copy_nonoverlapping;
use std::thread;
use std::time::Duration;

use chrono::Local;
use winctl2rust_core::{WinctlError, WinctlResult};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, ERROR_PRIVILEGE_NOT_HELD, ERROR_SUCCESS, GetLastError,
    GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, RPC_E_CHANGED_MODE, SetLastError, VARIANT_FALSE, VARIANT_TRUE,
    WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM,
};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender};
use windows::Win32::Media::Speech::{ISpVoice, SPF_ASYNC, SPF_DEFAULT, SpVoice};
use windows::Win32::System::Com::{
    CLSCTX_ALL, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize, IPersistFile,
};
use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows::Win32::System::Diagnostics::Debug::Beep;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, HKEY_USERS, KEY_WRITE, REG_BINARY, REG_DWORD,
    REG_EXPAND_SZ, REG_MULTI_SZ, REG_OPTION_NON_VOLATILE, REG_QWORD, REG_SZ, RegCloseKey, RegCreateKeyExW,
    RegSetValueExW,
};
use windows::Win32::System::Services::{
    CloseServiceHandle, ControlService, OpenSCManagerW, OpenServiceW, SC_HANDLE, SC_MANAGER_CONNECT,
    SERVICE_CONTROL_CONTINUE, SERVICE_CONTROL_PAUSE, SERVICE_CONTROL_STOP, SERVICE_PAUSE_CONTINUE, SERVICE_START,
    SERVICE_STATUS, SERVICE_STOP, StartServiceW,
};
use windows::Win32::System::Shutdown::{
    EWX_FORCE, EWX_FORCEIFHUNG, EWX_LOGOFF, EWX_POWEROFF, EWX_REBOOT, EWX_SHUTDOWN, ExitWindowsEx, LockWorkStation,
    SHTDN_REASON_MAJOR_OTHER,
};
use windows::Win32::System::TaskScheduler::{
    IAction, IExecAction, IPrincipal, IRegisteredTask, ITaskDefinition, ITaskService, ITimeTrigger, ITrigger,
    TASK_ACTION_EXEC, TASK_CREATE_OR_UPDATE, TASK_ENUM_HIDDEN, TASK_LOGON_INTERACTIVE_TOKEN, TASK_LOGON_S4U,
    TASK_LOGON_SERVICE_ACCOUNT, TASK_RUNLEVEL_HIGHEST, TASK_RUNLEVEL_LUA, TASK_STATE_DISABLED, TASK_STATE_QUEUED,
    TASK_STATE_READY, TASK_STATE_RUNNING, TASK_TRIGGER_TIME, TaskScheduler,
};
use windows::Win32::System::Threading::{
    ABOVE_NORMAL_PRIORITY_CLASS, BELOW_NORMAL_PRIORITY_CLASS, CREATE_NEW_CONSOLE, CREATE_NO_WINDOW,
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DETACHED_PROCESS, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, GetProcessId, HIGH_PRIORITY_CLASS, IDLE_PRIORITY_CLASS,
    InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST, NORMAL_PRIORITY_CLASS, OpenProcess,
    PROCESS_ACCESS_RIGHTS, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, REALTIME_PRIORITY_CLASS, STARTF_USESHOWWINDOW,
    STARTUPINFOEXW, STARTUPINFOW, SetPriorityClass, SetProcessAffinityMask, UpdateProcThreadAttribute,
    WaitForSingleObject,
};
use windows::Win32::System::Variant::{VARIANT, VT_I4, VariantClear};
use windows::Win32::UI::Shell::{
    IShellLinkW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW, ShellExecuteW, ShellLink,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowW, GetForegroundWindow, GetWindowThreadProcessId, HWND_BROADCAST, IsWindow, IsWindowVisible,
    PostMessageW, SC_MONITORPOWER, SHOW_WINDOW_CMD, SMTO_ABORTIFHUNG, SW_HIDE, SW_MINIMIZE, SW_RESTORE, SW_SHOW,
    SW_SHOWMAXIMIZED, SW_SHOWNORMAL, SendMessageTimeoutW, ShowWindow, WM_CLOSE, WM_SETTEXT, WM_SYSCOMMAND,
};
use windows::core::{BOOL, BSTR, HSTRING, Interface, PCWSTR, PWSTR};

use crate::atnow::{AtNowScheduleResult, AtNowTaskInfo, AtNowTaskRequest};
use crate::backend::CmdBackend;
use crate::from_proc::{
    FromProcessRequest, FromProcessResult, PROC_THREAD_ATTRIBUTE_PARENT_PROCESS_VALUE, PROCESS_CREATE_PROCESS_ACCESS,
    ProcessSummary,
};
use crate::run::{
    DEFAULT_WAIT_TIMEOUT_MS, LaunchProfile, LaunchResult, MAX_WAIT_TIMEOUT_MS, PriorityClass, RunAsMode, WindowState,
};
use crate::script::{
    ClipboardOp, MuteMode, PowerAction, RegValueKind, ScriptCommand, ScriptStepResult, ServiceAction, WinAction,
    WinSelector, apply_ini_operation, validate_shortcut_title,
};

#[derive(Debug, Default, Clone, Copy)]
pub struct Win32CmdBackend;

impl Win32CmdBackend {
    pub fn new() -> Self {
        Self
    }
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is an owned Win32 kernel handle closed once on drop.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct OwnedScHandle(SC_HANDLE);

impl Drop for OwnedScHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is an owned Service Control Manager/Service handle closed once on drop.
            unsafe {
                let _ = CloseServiceHandle(self.0);
            }
        }
    }
}

struct OwnedHKey(HKEY);

impl Drop for OwnedHKey {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is an owned registry key handle opened via `RegCreateKeyExW` and closed once on drop.
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

struct ComApartmentGuard {
    should_uninit: bool,
}

impl ComApartmentGuard {
    fn init(multithreaded: bool) -> WinctlResult<Self> {
        let model = if multithreaded {
            COINIT_MULTITHREADED
        } else {
            COINIT_APARTMENTTHREADED
        };
        // SAFETY: Initializes COM on the current thread with the requested apartment model.
        let hr = unsafe { CoInitializeEx(None, model) };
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

struct OwnedVariant(VARIANT);

impl OwnedVariant {
    fn empty() -> Self {
        Self(VARIANT::default())
    }

    fn from_i32(value: i32) -> Self {
        let mut v = VARIANT::default();
        // SAFETY: `v` is a freshly zeroed `VARIANT`; obtaining `&mut` to `Anonymous.Anonymous` initializes the active variant payload.
        let anon_mut = unsafe { &mut *v.Anonymous.Anonymous };
        anon_mut.vt = VT_I4;
        anon_mut.Anonymous.lVal = value;
        Self(v)
    }

    fn as_ref(&self) -> &VARIANT {
        &self.0
    }
}

impl Drop for OwnedVariant {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid initialized `VARIANT` (`VT_EMPTY` or `VT_I4`) cleared once on drop.
        unsafe {
            let _ = VariantClear(&raw mut self.0);
        }
    }
}

struct ClipboardGuard;

impl ClipboardGuard {
    fn open() -> WinctlResult<Self> {
        // SAFETY: Opens the clipboard associated with the current task (`hwnd = None`).
        unsafe { OpenClipboard(None) }.map_err(|e| map_win32_err(e, "OpenClipboard"))?;
        Ok(Self)
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        // SAFETY: `ClipboardGuard` is only created after `OpenClipboard` succeeds on the current thread.
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

struct ProcAttrListGuard {
    _storage: Vec<u64>,
    attr_list: LPPROC_THREAD_ATTRIBUTE_LIST,
}

impl ProcAttrListGuard {
    fn new(attribute_count: u32) -> WinctlResult<Self> {
        let mut size = 0usize;
        // SAFETY: First call with `None` buffer queries required byte size into `size`.
        unsafe {
            let _ = InitializeProcThreadAttributeList(None, attribute_count, None, &raw mut size);
        }
        if size == 0 {
            return Err(WinctlError::Win32 {
                code: 0,
                context: "InitializeProcThreadAttributeList returned zero size".to_string(),
            });
        }
        let words = size.div_ceil(size_of::<u64>());
        let mut storage = vec![0u64; words];
        let attr_list = LPPROC_THREAD_ATTRIBUTE_LIST(storage.as_mut_ptr().cast::<c_void>());
        // SAFETY: `storage` is 8-byte aligned and holds at least `size` bytes, and `_storage` is kept alive alongside `attr_list`.
        unsafe { InitializeProcThreadAttributeList(Some(attr_list), attribute_count, None, &raw mut size) }
            .map_err(|e| map_win32_err(e, "InitializeProcThreadAttributeList"))?;
        Ok(Self {
            _storage: storage,
            attr_list,
        })
    }

    fn raw(&self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.attr_list
    }
}

impl Drop for ProcAttrListGuard {
    fn drop(&mut self) {
        // SAFETY: `self.attr_list` was initialized by `InitializeProcThreadAttributeList` and `_storage` drops after `Drop::drop`.
        unsafe {
            DeleteProcThreadAttributeList(self.attr_list);
        }
    }
}

fn map_win32_err(err: windows::core::Error, context: &str) -> WinctlError {
    let code = err.code().0 as u32;
    let win32_code = code & 0xFFFF;
    if win32_code == ERROR_ACCESS_DENIED.0 || win32_code == ERROR_PRIVILEGE_NOT_HELD.0 {
        return WinctlError::PermissionDenied(format!("{context}: {} (code {win32_code})", err.message()));
    }
    if win32_code == ERROR_INVALID_PARAMETER.0 {
        return WinctlError::InvalidInput(format!("{context}: {} (code {win32_code})", err.message()));
    }
    WinctlError::win32(code, format!("{context}: {}", err.message()))
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn sw_from_window_state(state: WindowState) -> SHOW_WINDOW_CMD {
    match state {
        WindowState::Normal => SW_SHOWNORMAL,
        WindowState::Hidden => SW_HIDE,
        WindowState::Minimized => SW_MINIMIZE,
        WindowState::Maximized => SW_SHOWMAXIMIZED,
    }
}

fn priority_flag(priority: PriorityClass) -> PROCESS_CREATION_FLAGS {
    match priority {
        PriorityClass::Idle => IDLE_PRIORITY_CLASS,
        PriorityClass::BelowNormal => BELOW_NORMAL_PRIORITY_CLASS,
        PriorityClass::Normal => NORMAL_PRIORITY_CLASS,
        PriorityClass::AboveNormal => ABOVE_NORMAL_PRIORITY_CLASS,
        PriorityClass::High => HIGH_PRIORITY_CLASS,
        PriorityClass::Realtime => REALTIME_PRIORITY_CLASS,
    }
}

impl CmdBackend for Win32CmdBackend {
    fn execute_script(&self, cmd: &ScriptCommand) -> WinctlResult<ScriptStepResult> {
        match cmd {
            ScriptCommand::Speak { text, async_mode } => {
                let _com = ComApartmentGuard::init(false)?;
                // SAFETY: COM is initialized via `_com`; instantiates SAPI `SpVoice` COM object.
                let voice: ISpVoice = unsafe { CoCreateInstance(&SpVoice, None, CLSCTX_ALL) }
                    .map_err(|e| map_win32_err(e, "CoCreateInstance(SpVoice)"))?;
                let flags = if *async_mode {
                    SPF_ASYNC.0 as u32
                } else {
                    SPF_DEFAULT.0 as u32
                };
                let wide = HSTRING::from(text.as_str());
                // SAFETY: `voice` is a valid `ISpVoice` COM interface and `wide` is a valid UTF-16 `HSTRING`.
                unsafe { voice.Speak(&wide, flags, None) }.map_err(|e| map_win32_err(e, "ISpVoice::Speak"))?;
                Ok(ScriptStepResult {
                    verb: "speak".to_string(),
                    applied: true,
                    detail: format!("Spoke {} chars", text.len()),
                })
            }
            ScriptCommand::Clipboard { op, text } => {
                let _clip = ClipboardGuard::open()?;
                // SAFETY: Clipboard is open on the current thread via `_clip`.
                unsafe { EmptyClipboard() }.map_err(|e| map_win32_err(e, "EmptyClipboard"))?;
                if matches!(op, ClipboardOp::Set) {
                    let payload = text.as_deref().unwrap_or("");
                    let wide = to_wide_null(payload);
                    let byte_len = wide.len() * size_of::<u16>();
                    // SAFETY: Allocates moveable global memory block of `byte_len` bytes for `CF_UNICODETEXT`.
                    let hglobal: HGLOBAL =
                        unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) }.map_err(|e| map_win32_err(e, "GlobalAlloc"))?;
                    // SAFETY: Locks `hglobal` just allocated above.
                    let ptr = unsafe { GlobalLock(hglobal) };
                    if ptr.is_null() {
                        // SAFETY: `hglobal` was not transferred to clipboard and is freed on lock failure.
                        unsafe {
                            let _ = GlobalFree(Some(hglobal));
                        }
                        return Err(WinctlError::win32(0, "GlobalLock returned null"));
                    }
                    // SAFETY: `ptr` points to `byte_len` bytes (`wide.len()` u16 units) and `wide` is disjoint.
                    unsafe {
                        copy_nonoverlapping(wide.as_ptr(), ptr.cast::<u16>(), wide.len());
                    }
                    // SAFETY: `hglobal` was locked above and copy is complete.
                    unsafe {
                        let _ = GlobalUnlock(hglobal);
                    }
                    // SAFETY: Clipboard is open and `hglobal` is unlocked; ownership transfers to the OS on `Ok`.
                    let set_res = unsafe { SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(hglobal.0))) };
                    if let Err(e) = set_res {
                        // SAFETY: `SetClipboardData` failed, so caller retains ownership of `hglobal` and frees it.
                        unsafe {
                            let _ = GlobalFree(Some(hglobal));
                        }
                        return Err(map_win32_err(e, "SetClipboardData"));
                    }
                }
                Ok(ScriptStepResult {
                    verb: "clipboard".to_string(),
                    applied: true,
                    detail: format!("Clipboard {op:?} completed"),
                })
            }
            ScriptCommand::MuteSysVolume { mode } => {
                let _com = ComApartmentGuard::init(true)?;
                // SAFETY: COM is initialized via `_com`; creates `MMDeviceEnumerator`.
                let enumerator: IMMDeviceEnumerator =
                    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                        .map_err(|e| map_win32_err(e, "CoCreateInstance(MMDeviceEnumerator)"))?;
                // SAFETY: Queries default console render audio endpoint on valid `enumerator`.
                let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
                    .map_err(|e| map_win32_err(e, "GetDefaultAudioEndpoint"))?;
                // SAFETY: Activates `IAudioEndpointVolume` on valid `IMMDevice`.
                let endpoint: IAudioEndpointVolume = unsafe { device.Activate(CLSCTX_ALL, None) }
                    .map_err(|e| map_win32_err(e, "IMMDevice::Activate(IAudioEndpointVolume)"))?;
                let target_mute = match mode {
                    MuteMode::Unmute => false,
                    MuteMode::Mute => true,
                    MuteMode::Toggle => {
                        // SAFETY: Reads current mute state from valid `endpoint`.
                        !unsafe { endpoint.GetMute() }
                            .map_err(|e| map_win32_err(e, "IAudioEndpointVolume::GetMute"))?
                            .as_bool()
                    }
                };
                // SAFETY: Updates mute state on valid `endpoint` with null event-context GUID pointer.
                unsafe { endpoint.SetMute(target_mute, std::ptr::null()) }
                    .map_err(|e| map_win32_err(e, "IAudioEndpointVolume::SetMute"))?;
                Ok(ScriptStepResult {
                    verb: "mutesysvolume".to_string(),
                    applied: true,
                    detail: format!("Set mute={target_mute}"),
                })
            }
            ScriptCommand::SetVolume { device, left, right } => {
                if *device != 0 {
                    return Err(WinctlError::InvalidInput(format!(
                        "setvolume device index {device} is not supported in Win32CmdBackend (only default device 0 is supported)"
                    )));
                }
                let _com = ComApartmentGuard::init(true)?;
                // SAFETY: COM is initialized via `_com`; creates `MMDeviceEnumerator`.
                let enumerator: IMMDeviceEnumerator =
                    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                        .map_err(|e| map_win32_err(e, "CoCreateInstance(MMDeviceEnumerator)"))?;
                // SAFETY: Queries default console render audio endpoint on valid `enumerator`.
                let endpoint_device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
                    .map_err(|e| map_win32_err(e, "GetDefaultAudioEndpoint"))?;
                // SAFETY: Activates `IAudioEndpointVolume` on valid `endpoint_device`.
                let endpoint: IAudioEndpointVolume = unsafe { endpoint_device.Activate(CLSCTX_ALL, None) }
                    .map_err(|e| map_win32_err(e, "IMMDevice::Activate(IAudioEndpointVolume)"))?;
                let avg = (f32::from(*left) + f32::from(*right)) / (2.0 * 65535.0);
                if !avg.is_finite() {
                    return Err(WinctlError::InvalidInput("setvolume scalar must be finite".to_string()));
                }
                let scalar = avg.clamp(0.0, 1.0);
                // SAFETY: Sets normalized scalar `[0.0, 1.0]` on valid `endpoint` with null event-context pointer.
                unsafe { endpoint.SetMasterVolumeLevelScalar(scalar, std::ptr::null()) }
                    .map_err(|e| map_win32_err(e, "SetMasterVolumeLevelScalar"))?;
                Ok(ScriptStepResult {
                    verb: "setvolume".to_string(),
                    applied: true,
                    detail: format!("Set master volume scalar={scalar:.3}"),
                })
            }
            ScriptCommand::Monitor { state } => {
                // SAFETY: Broadcasts asynchronous `WM_SYSCOMMAND` (`SC_MONITORPOWER`) to top-level windows.
                unsafe {
                    PostMessageW(
                        Some(HWND_BROADCAST),
                        WM_SYSCOMMAND,
                        WPARAM(SC_MONITORPOWER as usize),
                        LPARAM(state.lparam_code()),
                    )
                }
                .map_err(|e| map_win32_err(e, "PostMessageW(SC_MONITORPOWER)"))?;
                Ok(ScriptStepResult {
                    verb: "monitor".to_string(),
                    applied: true,
                    detail: format!("Broadcast monitor state {state:?}"),
                })
            }
            ScriptCommand::ScreenSaver => {
                const SC_SCREENSAVE_CMD: usize = 0xF140;
                // SAFETY: Broadcasts asynchronous `WM_SYSCOMMAND` (`SC_SCREENSAVE`) to top-level windows.
                unsafe {
                    PostMessageW(
                        Some(HWND_BROADCAST),
                        WM_SYSCOMMAND,
                        WPARAM(SC_SCREENSAVE_CMD),
                        LPARAM(0),
                    )
                }
                .map_err(|e| map_win32_err(e, "PostMessageW(SC_SCREENSAVE)"))?;
                Ok(ScriptStepResult {
                    verb: "screensaver".to_string(),
                    applied: true,
                    detail: "Broadcast SC_SCREENSAVE".to_string(),
                })
            }
            ScriptCommand::Shortcut {
                target,
                folder,
                title,
                args,
                working_dir,
                icon_file,
                icon_idx,
                show_cmd,
                hotkey,
                description,
            } => {
                let _com = ComApartmentGuard::init(false)?;
                let clsid_shell_link = ShellLink;
                // SAFETY: COM is initialized via `_com`; creates in-proc `ShellLink` COM object.
                let link: IShellLinkW =
                    unsafe { CoCreateInstance(&raw const clsid_shell_link, None, CLSCTX_INPROC_SERVER) }
                        .map_err(|e| map_win32_err(e, "CoCreateInstance(ShellLink)"))?;
                // SAFETY: `link` is a valid `IShellLinkW` and temporary `HSTRING` outlives the call.
                unsafe { link.SetPath(&HSTRING::from(target.as_str())) }
                    .map_err(|e| map_win32_err(e, "IShellLinkW::SetPath"))?;
                if let Some(a) = args {
                    // SAFETY: `link` is a valid `IShellLinkW` and temporary `HSTRING` outlives the call.
                    unsafe { link.SetArguments(&HSTRING::from(a.as_str())) }
                        .map_err(|e| map_win32_err(e, "IShellLinkW::SetArguments"))?;
                }
                if let Some(wd) = working_dir {
                    // SAFETY: `link` is a valid `IShellLinkW` and temporary `HSTRING` outlives the call.
                    unsafe { link.SetWorkingDirectory(&HSTRING::from(wd.as_str())) }
                        .map_err(|e| map_win32_err(e, "IShellLinkW::SetWorkingDirectory"))?;
                }
                if let Some(desc) = description {
                    // SAFETY: `link` is a valid `IShellLinkW` and temporary `HSTRING` outlives the call.
                    unsafe { link.SetDescription(&HSTRING::from(desc.as_str())) }
                        .map_err(|e| map_win32_err(e, "IShellLinkW::SetDescription"))?;
                }
                if let Some(icon) = icon_file {
                    // SAFETY: `link` is a valid `IShellLinkW` and temporary `HSTRING` outlives the call.
                    unsafe { link.SetIconLocation(&HSTRING::from(icon.as_str()), icon_idx.unwrap_or(0)) }
                        .map_err(|e| map_win32_err(e, "IShellLinkW::SetIconLocation"))?;
                }
                // SAFETY: `link` is a valid `IShellLinkW`.
                unsafe { link.SetShowCmd(sw_from_window_state(*show_cmd)) }
                    .map_err(|e| map_win32_err(e, "IShellLinkW::SetShowCmd"))?;
                if let Some(hk) = hotkey {
                    // SAFETY: `link` is a valid `IShellLinkW`.
                    unsafe { link.SetHotkey(*hk) }.map_err(|e| map_win32_err(e, "IShellLinkW::SetHotkey"))?;
                }
                let safe_title = validate_shortcut_title(title)?;
                let mut lnk_path = PathBuf::from(folder);
                lnk_path.push(format!("{safe_title}.lnk"));
                winctl2rust_core::ensure_no_symlink_components(&lnk_path, "shortcut.lnk_path")?;
                let persist: IPersistFile = link.cast().map_err(|e| map_win32_err(e, "IPersistFile cast"))?;
                let path_h = HSTRING::from(lnk_path.to_string_lossy().as_ref());
                // SAFETY: `persist` is a valid `IPersistFile` interface and `path_h` is a NUL-terminated UTF-16 path.
                unsafe { persist.Save(&path_h, true) }.map_err(|e| map_win32_err(e, "IPersistFile::Save"))?;
                Ok(ScriptStepResult {
                    verb: "shortcut".to_string(),
                    applied: true,
                    detail: format!("Saved shortcut {}", lnk_path.display()),
                })
            }
            ScriptCommand::IniFile {
                op,
                file,
                section,
                key,
                value,
            } => {
                apply_ini_operation(*op, file, section, key.as_deref(), value.as_deref())?;
                Ok(ScriptStepResult {
                    verb: "inifile".to_string(),
                    applied: true,
                    detail: format!("Updated INI {}", file.display()),
                })
            }
            ScriptCommand::RegSetVal {
                reg_type,
                key,
                value_name,
                data,
            } => {
                let (root, subkey) = split_registry_key(key)?;
                let subkey_h = HSTRING::from(subkey);
                let mut hkey = HKEY::default();
                // SAFETY: Opens/creates `subkey_h` under predefined `root` hive into `hkey`, closed by `OwnedHKey`.
                let status = unsafe {
                    RegCreateKeyExW(
                        root,
                        &subkey_h,
                        None,
                        None,
                        REG_OPTION_NON_VOLATILE,
                        KEY_WRITE,
                        None,
                        &raw mut hkey,
                        None,
                    )
                };
                if status != ERROR_SUCCESS {
                    return Err(map_win32_status(status.0, "RegCreateKeyExW"));
                }
                let _guard = OwnedHKey(hkey);
                let (win_type, bytes) = encode_registry_bytes(*reg_type, data)?;
                let val_h = HSTRING::from(value_name.as_str());
                // SAFETY: `hkey` is open with `KEY_WRITE` and `bytes` slice encodes a valid payload for `win_type`.
                let set_status = unsafe { RegSetValueExW(hkey, &val_h, None, win_type, Some(&bytes)) };
                if set_status != ERROR_SUCCESS {
                    return Err(map_win32_status(set_status.0, "RegSetValueExW"));
                }
                Ok(ScriptStepResult {
                    verb: "regsetval".to_string(),
                    applied: true,
                    detail: format!("Wrote {key}\\{value_name}"),
                })
            }
            ScriptCommand::Service { action, name } => {
                // SAFETY: Connects to local Service Control Manager with `SC_MANAGER_CONNECT`, closed by `OwnedScHandle`.
                let scm = unsafe { OpenSCManagerW(None, None, SC_MANAGER_CONNECT) }
                    .map_err(|e| map_win32_err(e, "OpenSCManagerW"))?;
                let _scm_guard = OwnedScHandle(scm);
                let desired = match action {
                    ServiceAction::Start => SERVICE_START,
                    ServiceAction::Stop => SERVICE_STOP,
                    ServiceAction::Pause | ServiceAction::Continue => SERVICE_PAUSE_CONTINUE,
                    ServiceAction::Restart => SERVICE_START | SERVICE_STOP,
                };
                // SAFETY: Opens named service under valid `scm` handle, closed by `OwnedScHandle`.
                let svc = unsafe { OpenServiceW(scm, &HSTRING::from(name.as_str()), desired) }
                    .map_err(|e| map_win32_err(e, "OpenServiceW"))?;
                let _svc_guard = OwnedScHandle(svc);
                let mut status = SERVICE_STATUS::default();
                match action {
                    ServiceAction::Start => {
                        // SAFETY: Starts valid `svc` handle with no service argument vector.
                        unsafe { StartServiceW(svc, None) }.map_err(|e| map_win32_err(e, "StartServiceW"))?
                    }
                    ServiceAction::Stop => {
                        // SAFETY: Sends `SERVICE_CONTROL_STOP` to valid `svc` with stack `status` out-pointer.
                        unsafe { ControlService(svc, SERVICE_CONTROL_STOP, &raw mut status) }
                            .map_err(|e| map_win32_err(e, "ControlService(STOP)"))?
                    }
                    ServiceAction::Pause => {
                        // SAFETY: Sends `SERVICE_CONTROL_PAUSE` to valid `svc` with stack `status` out-pointer.
                        unsafe { ControlService(svc, SERVICE_CONTROL_PAUSE, &raw mut status) }
                            .map_err(|e| map_win32_err(e, "ControlService(PAUSE)"))?
                    }
                    ServiceAction::Continue => {
                        // SAFETY: Sends `SERVICE_CONTROL_CONTINUE` to valid `svc` with stack `status` out-pointer.
                        unsafe { ControlService(svc, SERVICE_CONTROL_CONTINUE, &raw mut status) }
                            .map_err(|e| map_win32_err(e, "ControlService(CONTINUE)"))?
                    }
                    ServiceAction::Restart => {
                        // SAFETY: Requests stop on valid `svc`, waits briefly, then starts `svc`.
                        let _ = unsafe { ControlService(svc, SERVICE_CONTROL_STOP, &raw mut status) };
                        thread::sleep(Duration::from_millis(250));
                        // SAFETY: `svc` was opened with `SERVICE_START | SERVICE_STOP`.
                        unsafe { StartServiceW(svc, None) }.map_err(|e| map_win32_err(e, "StartServiceW"))?;
                    }
                }
                Ok(ScriptStepResult {
                    verb: "service".to_string(),
                    applied: true,
                    detail: format!("Service '{name}' {action:?} dispatched"),
                })
            }
            ScriptCommand::Win {
                action,
                find_by,
                target,
                extra,
            } => {
                let hwnds = match find_by {
                    WinSelector::Title => {
                        // SAFETY: Searches top-level windows matching UTF-16 `target` title.
                        let hwnd = unsafe { FindWindowW(None, &HSTRING::from(target.as_str())) }
                            .map_err(|e| map_win32_err(e, "FindWindowW(title)"))?;
                        vec![hwnd]
                    }
                    WinSelector::Class => {
                        // SAFETY: Searches top-level windows matching UTF-16 `target` class name.
                        let hwnd = unsafe { FindWindowW(&HSTRING::from(target.as_str()), None) }
                            .map_err(|e| map_win32_err(e, "FindWindowW(class)"))?;
                        vec![hwnd]
                    }
                    WinSelector::Handle => {
                        let parsed = parse_usize_handle(target)?;
                        if parsed == 0 || parsed == 0xFFFF {
                            return Err(WinctlError::InvalidInput(format!(
                                "HWND(0x{parsed:x}) is not a valid target window handle"
                            )));
                        }
                        let hwnd = HWND(parsed as *mut c_void);
                        // SAFETY: `IsWindow` safely checks whether `hwnd` refers to an existing window.
                        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                            return Err(WinctlError::InvalidInput(format!(
                                "HWND(0x{parsed:x}) does not refer to an existing window"
                            )));
                        }
                        vec![hwnd]
                    }
                    WinSelector::Active => {
                        // SAFETY: Queries current foreground window handle.
                        let fg = unsafe { GetForegroundWindow() };
                        if fg.0.is_null() {
                            return Err(WinctlError::InvalidInput(
                                "no active foreground window found".to_string(),
                            ));
                        }
                        vec![fg]
                    }
                    WinSelector::AllTop => {
                        let list = enumerate_top_level_windows(true)?;
                        if list.is_empty() {
                            return Err(WinctlError::InvalidInput(
                                "no visible top-level windows found".to_string(),
                            ));
                        }
                        list
                    }
                    WinSelector::Process => {
                        let matching_pids = if let Ok(pid) = target.trim().parse::<u32>() {
                            let mut set = HashSet::new();
                            set.insert(pid);
                            set
                        } else {
                            let target_lower = target.trim().to_ascii_lowercase();
                            let procs = self.list_candidate_processes()?;
                            procs
                                .into_iter()
                                .filter(|p| {
                                    let name_lower = p.process_name.to_ascii_lowercase();
                                    let stem_lower = name_lower.strip_suffix(".exe").unwrap_or(&name_lower);
                                    name_lower == target_lower || stem_lower == target_lower
                                })
                                .map(|p| p.pid)
                                .collect()
                        };
                        if matching_pids.is_empty() {
                            return Err(WinctlError::InvalidInput(format!(
                                "no running process matched '{target}'"
                            )));
                        }
                        let mut matched = Vec::new();
                        for hwnd in enumerate_top_level_windows(false)? {
                            let mut pid = 0u32;
                            // SAFETY: `pid` is a valid stack `u32` out-pointer.
                            unsafe {
                                let _ = GetWindowThreadProcessId(hwnd, Some(&raw mut pid));
                            }
                            if matching_pids.contains(&pid) {
                                matched.push(hwnd);
                            }
                        }
                        if matched.is_empty() {
                            return Err(WinctlError::InvalidInput(format!(
                                "no top-level windows found for process '{target}'"
                            )));
                        }
                        matched
                    }
                };
                let settext_payload = if matches!(find_by, WinSelector::Active | WinSelector::AllTop)
                    && extra.is_none()
                    && !target.is_empty()
                {
                    target.as_str()
                } else {
                    extra.as_deref().unwrap_or("")
                };
                let txt = (*action == WinAction::SetText).then(|| to_wide_null(settext_payload));
                for hwnd in &hwnds {
                    match action {
                        WinAction::Show => {
                            // SAFETY: `ShowWindow` safely validates `*hwnd` in user32/win32k.
                            unsafe {
                                let _ = ShowWindow(*hwnd, SW_SHOW);
                            }
                        }
                        WinAction::Hide => {
                            // SAFETY: `ShowWindow` safely validates `*hwnd` in user32/win32k.
                            unsafe {
                                let _ = ShowWindow(*hwnd, SW_HIDE);
                            }
                        }
                        WinAction::Min => {
                            // SAFETY: `ShowWindow` safely validates `*hwnd` in user32/win32k.
                            unsafe {
                                let _ = ShowWindow(*hwnd, SW_MINIMIZE);
                            }
                        }
                        WinAction::Max => {
                            // SAFETY: `ShowWindow` safely validates `*hwnd` in user32/win32k.
                            unsafe {
                                let _ = ShowWindow(*hwnd, SW_SHOWMAXIMIZED);
                            }
                        }
                        WinAction::Normal | WinAction::Activate => {
                            // SAFETY: `ShowWindow` safely validates `*hwnd` in user32/win32k.
                            unsafe {
                                let _ = ShowWindow(*hwnd, SW_RESTORE);
                            }
                        }
                        WinAction::Close => {
                            // SAFETY: Posts asynchronous `WM_CLOSE` to `*hwnd`.
                            unsafe {
                                PostMessageW(Some(*hwnd), WM_CLOSE, WPARAM(0), LPARAM(0))
                                    .map_err(|e| map_win32_err(e, "PostMessageW(WM_CLOSE)"))?;
                            }
                        }
                        WinAction::SetText => {
                            if let Some(ref wide) = txt {
                                let mut _res: usize = 0;
                                // SAFETY: `wide` is a NUL-terminated UTF-16 buffer outliving the bounded `SendMessageTimeoutW` call.
                                unsafe {
                                    let _ = SendMessageTimeoutW(
                                        *hwnd,
                                        WM_SETTEXT,
                                        WPARAM(0),
                                        LPARAM(wide.as_ptr() as isize),
                                        SMTO_ABORTIFHUNG,
                                        2000,
                                        Some(&raw mut _res),
                                    );
                                }
                            }
                        }
                    }
                }
                Ok(ScriptStepResult {
                    verb: "win".to_string(),
                    applied: true,
                    detail: format!(
                        "Window action {action:?} applied to {} window(s) for '{target}'",
                        hwnds.len()
                    ),
                })
            }
            ScriptCommand::Beep { freq_hz, duration_ms } => {
                // SAFETY: Standard Win32 tone generation call with scalar frequency and duration parameters.
                unsafe { Beep(*freq_hz, *duration_ms) }.map_err(|e| map_win32_err(e, "Beep"))?;
                Ok(ScriptStepResult {
                    verb: "beep".to_string(),
                    applied: true,
                    detail: format!("Beeped {freq_hz}Hz for {duration_ms}ms"),
                })
            }
            ScriptCommand::Wait { ms } => {
                thread::sleep(Duration::from_millis(*ms));
                Ok(ScriptStepResult {
                    verb: "wait".to_string(),
                    applied: true,
                    detail: format!("Waited {ms}ms"),
                })
            }
            ScriptCommand::Exec { show_mode, exe, args } => {
                let profile = LaunchProfile {
                    exe_path: exe.clone(),
                    args: args.clone(),
                    window_state: *show_mode,
                    ..LaunchProfile::default()
                };
                let res = self.launch_process(&profile)?;
                Ok(ScriptStepResult {
                    verb: "exec".to_string(),
                    applied: true,
                    detail: format!("Launched PID {:?}", res.pid),
                })
            }
            ScriptCommand::ShellExec {
                verb,
                target,
                params,
                dir,
            } => {
                let verb_h = HSTRING::from(verb.as_str());
                let target_h = HSTRING::from(target.as_str());
                let params_h = params.as_deref().map(HSTRING::from);
                let dir_h = dir.as_deref().map(HSTRING::from);
                // SAFETY: All `HSTRING` buffers remain alive for the duration of `ShellExecuteW`.
                let hinst = unsafe {
                    ShellExecuteW(
                        None,
                        &verb_h,
                        &target_h,
                        params_h.as_ref().map(|h| PCWSTR(h.as_ptr())).unwrap_or(PCWSTR::null()),
                        dir_h.as_ref().map(|h| PCWSTR(h.as_ptr())).unwrap_or(PCWSTR::null()),
                        SW_SHOWNORMAL,
                    )
                };
                let code = hinst.0 as usize;
                if code <= 32 {
                    return Err(WinctlError::win32(
                        u32::try_from(code).unwrap_or(u32::MAX),
                        "ShellExecuteW",
                    ));
                }
                Ok(ScriptStepResult {
                    verb: "shellexec".to_string(),
                    applied: true,
                    detail: format!("ShellExecuteW('{verb}', '{target}') succeeded"),
                })
            }
            ScriptCommand::Power { action } => {
                match action {
                    PowerAction::LockWorkstation => {
                        // SAFETY: Requests interactive session lock on the current workstation.
                        unsafe { LockWorkStation() }.map_err(|e| map_win32_err(e, "LockWorkStation"))?
                    }
                    PowerAction::Logoff { force } => {
                        let mut flags = EWX_LOGOFF;
                        if *force {
                            flags |= EWX_FORCE | EWX_FORCEIFHUNG;
                        }
                        // SAFETY: Requests session logoff via `ExitWindowsEx` with validated flags.
                        unsafe { ExitWindowsEx(flags, SHTDN_REASON_MAJOR_OTHER) }
                            .map_err(|e| map_win32_err(e, "ExitWindowsEx(LOGOFF)"))?;
                    }
                    PowerAction::Reboot { force } => {
                        let mut flags = EWX_REBOOT;
                        if *force {
                            flags |= EWX_FORCE | EWX_FORCEIFHUNG;
                        }
                        // SAFETY: Requests system reboot via `ExitWindowsEx` with validated flags.
                        unsafe { ExitWindowsEx(flags, SHTDN_REASON_MAJOR_OTHER) }
                            .map_err(|e| map_win32_err(e, "ExitWindowsEx(REBOOT)"))?;
                    }
                    PowerAction::Shutdown { force } => {
                        let mut flags = EWX_SHUTDOWN | EWX_POWEROFF;
                        if *force {
                            flags |= EWX_FORCE | EWX_FORCEIFHUNG;
                        }
                        // SAFETY: Requests system poweroff via `ExitWindowsEx` with validated flags.
                        unsafe { ExitWindowsEx(flags, SHTDN_REASON_MAJOR_OTHER) }
                            .map_err(|e| map_win32_err(e, "ExitWindowsEx(SHUTDOWN)"))?;
                    }
                }
                Ok(ScriptStepResult {
                    verb: "power".to_string(),
                    applied: true,
                    detail: format!("Executed {action:?}"),
                })
            }
        }
    }

    fn launch_process(&self, profile: &LaunchProfile) -> WinctlResult<LaunchResult> {
        profile.validate()?;
        let cmd_line = profile.build_command_line();

        if profile.run_as_mode == RunAsMode::Administrator {
            let verb_h = HSTRING::from("runas");
            let file_h = HSTRING::from(profile.exe_path.as_str());
            let joined_args = profile
                .args
                .iter()
                .map(|a| crate::run::quote_windows_arg(a))
                .collect::<Vec<_>>()
                .join(" ");
            let params_h = (!joined_args.is_empty()).then(|| HSTRING::from(joined_args));
            let dir_h = profile.working_dir.as_deref().map(HSTRING::from);

            let mut sei = SHELLEXECUTEINFOW {
                cbSize: u32::try_from(size_of::<SHELLEXECUTEINFOW>()).unwrap_or(u32::MAX),
                fMask: SEE_MASK_NOCLOSEPROCESS,
                lpVerb: PCWSTR(verb_h.as_ptr()),
                lpFile: PCWSTR(file_h.as_ptr()),
                lpParameters: params_h.as_ref().map(|h| PCWSTR(h.as_ptr())).unwrap_or(PCWSTR::null()),
                lpDirectory: dir_h.as_ref().map(|h| PCWSTR(h.as_ptr())).unwrap_or(PCWSTR::null()),
                nShow: sw_from_window_state(profile.window_state).0,
                ..Default::default()
            };
            // SAFETY: `sei` and all referenced `HSTRING` buffers live on this stack frame; returned `hProcess` is wrapped in `OwnedHandle`.
            unsafe { ShellExecuteExW(&raw mut sei) }.map_err(|e| map_win32_err(e, "ShellExecuteExW(runas)"))?;
            let _proc_guard = OwnedHandle(sei.hProcess);
            let pid = if !sei.hProcess.is_invalid() {
                // SAFETY: `sei.hProcess` is a valid process handle owned by `_proc_guard`.
                unsafe {
                    let _ = SetPriorityClass(sei.hProcess, priority_flag(profile.priority_class));
                }
                if let Some(mask) = profile.affinity_mask {
                    // SAFETY: `sei.hProcess` is a valid process handle owned by `_proc_guard`.
                    unsafe {
                        let _ = SetProcessAffinityMask(sei.hProcess, mask);
                    }
                }
                // SAFETY: `sei.hProcess` is a valid process handle owned by `_proc_guard`.
                let raw_pid = unsafe { GetProcessId(sei.hProcess) };
                (raw_pid != 0).then_some(raw_pid)
            } else {
                None
            };
            let timeout_ms = profile.wait_timeout_ms.unwrap_or(DEFAULT_WAIT_TIMEOUT_MS);
            let exit_code = if profile.wait_for_exit && !sei.hProcess.is_invalid() {
                wait_and_read_exit_code(sei.hProcess, timeout_ms)?
            } else {
                None
            };
            return Ok(LaunchResult {
                pid,
                command_line: cmd_line,
                run_as: "Administrator".to_string(),
                exit_code,
            });
        }

        let mut cmd_wide = to_wide_null(&cmd_line);
        let dir_h = profile.working_dir.as_deref().map(HSTRING::from);
        let env_block = profile.build_utf16_env_block();
        let mut flags = CREATE_UNICODE_ENVIRONMENT | priority_flag(profile.priority_class);
        if profile.new_console {
            flags |= CREATE_NEW_CONSOLE;
        }
        if profile.no_window {
            flags |= CREATE_NO_WINDOW;
        }
        if profile.detached {
            flags |= DETACHED_PROCESS;
        }

        let si = STARTUPINFOW {
            cb: u32::try_from(size_of::<STARTUPINFOW>()).unwrap_or(u32::MAX),
            dwFlags: STARTF_USESHOWWINDOW,
            wShowWindow: u16::try_from(sw_from_window_state(profile.window_state).0).unwrap_or(0),
            ..Default::default()
        };
        let mut pi = PROCESS_INFORMATION::default();
        // SAFETY: `cmd_wide` is mutable NUL-terminated UTF-16 (`quote_windows_arg` quotes `exe_path`), `env_block` is double-NUL UTF-16 with `CREATE_UNICODE_ENVIRONMENT`, and output handles are wrapped in `OwnedHandle`.
        unsafe {
            CreateProcessW(
                None,
                Some(PWSTR(cmd_wide.as_mut_ptr())),
                None,
                None,
                false,
                flags,
                Some(env_block.as_ptr().cast::<c_void>()),
                dir_h.as_ref().map(|h| PCWSTR(h.as_ptr())).unwrap_or(PCWSTR::null()),
                &raw const si,
                &raw mut pi,
            )
        }
        .map_err(|e| map_win32_err(e, "CreateProcessW"))?;

        let _proc_guard = OwnedHandle(pi.hProcess);
        let _thread_guard = OwnedHandle(pi.hThread);

        if let Some(mask) = profile.affinity_mask {
            // SAFETY: `pi.hProcess` is a valid process handle owned by `_proc_guard`.
            unsafe { SetProcessAffinityMask(pi.hProcess, mask) }
                .map_err(|e| map_win32_err(e, "SetProcessAffinityMask"))?;
        }
        let timeout_ms = profile.wait_timeout_ms.unwrap_or(DEFAULT_WAIT_TIMEOUT_MS);
        let exit_code = if profile.wait_for_exit {
            wait_and_read_exit_code(pi.hProcess, timeout_ms)?
        } else {
            None
        };

        Ok(LaunchResult {
            pid: Some(pi.dwProcessId),
            command_line: cmd_line,
            run_as: "CurrentUser".to_string(),
            exit_code,
        })
    }

    fn list_candidate_processes(&self) -> WinctlResult<Vec<ProcessSummary>> {
        // SAFETY: Captures a process snapshot via Toolhelp32; closed on drop by `OwnedHandle`.
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }
            .map_err(|e| map_win32_err(e, "CreateToolhelp32Snapshot"))?;
        let _guard = OwnedHandle(snap);

        let mut entry = PROCESSENTRY32W {
            dwSize: u32::try_from(size_of::<PROCESSENTRY32W>()).unwrap_or(u32::MAX),
            ..Default::default()
        };
        let mut out = Vec::new();

        // SAFETY: `snap` is a valid snapshot handle and `entry.dwSize` is initialized to `size_of::<PROCESSENTRY32W>()`.
        let first_ok = unsafe { Process32FirstW(snap, &raw mut entry) }.is_ok();
        if first_ok {
            loop {
                let nul = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..nul]);
                let hint = if entry.th32ProcessID <= 4 || name.eq_ignore_ascii_case("services.exe") {
                    "SYSTEM/Protected (requires Elevation/SeDebugPrivilege)".to_string()
                } else {
                    "Standard/Desktop".to_string()
                };
                out.push(ProcessSummary {
                    pid: entry.th32ProcessID,
                    ppid: entry.th32ParentProcessID,
                    process_name: name,
                    threads: entry.cntThreads,
                    elevation_hint: hint,
                });
                // SAFETY: Advances enumeration on valid `snap` into initialized `entry`.
                let next_res = unsafe { Process32NextW(snap, &raw mut entry) };
                if next_res.is_err() {
                    break;
                }
            }
        }

        Ok(out)
    }

    fn spawn_from_parent(&self, req: &FromProcessRequest) -> WinctlResult<FromProcessResult> {
        req.validate()?;
        // SAFETY: Opens `req.parent_pid` with `PROCESS_CREATE_PROCESS`, closed on scope exit by `_parent_guard`.
        let parent_handle = unsafe {
            OpenProcess(
                PROCESS_ACCESS_RIGHTS(PROCESS_CREATE_PROCESS_ACCESS),
                false,
                req.parent_pid,
            )
        }
        .map_err(|e| {
            map_win32_err(
                e,
                &format!("OpenProcess(PROCESS_CREATE_PROCESS, pid={})", req.parent_pid),
            )
        })?;
        let _parent_guard = OwnedHandle(parent_handle);

        let attr_guard = ProcAttrListGuard::new(1)?;
        let raw_parent: HANDLE = parent_handle;
        // SAFETY: `raw_parent` lives on this stack frame until after `CreateProcessW` and `attr_guard` is dropped, satisfying `UpdateProcThreadAttribute`'s pointer lifetime contract.
        unsafe {
            UpdateProcThreadAttribute(
                attr_guard.raw(),
                0,
                PROC_THREAD_ATTRIBUTE_PARENT_PROCESS_VALUE,
                Some((&raw const raw_parent).cast::<c_void>()),
                size_of::<HANDLE>(),
                None,
                None,
            )
        }
        .map_err(|e| map_win32_err(e, "UpdateProcThreadAttribute(PROC_THREAD_ATTRIBUTE_PARENT_PROCESS)"))?;

        let cmd_line = req.build_command_line();
        let mut cmd_wide = to_wide_null(&cmd_line);
        let dir_h = req.working_dir.as_deref().map(HSTRING::from);

        let mut flags = EXTENDED_STARTUPINFO_PRESENT;
        if req.new_console {
            flags |= CREATE_NEW_CONSOLE;
        }

        // SAFETY: `STARTUPINFOEXW` is a plain-old-data C struct valid when zeroed.
        let mut si_ex: STARTUPINFOEXW = unsafe { zeroed() };
        si_ex.StartupInfo.cb = u32::try_from(size_of::<STARTUPINFOEXW>()).unwrap_or(u32::MAX);
        si_ex.lpAttributeList = attr_guard.raw();

        let mut pi = PROCESS_INFORMATION::default();
        // SAFETY: `si_ex` has `cb = size_of::<STARTUPINFOEXW>()` with `EXTENDED_STARTUPINFO_PRESENT`, `attr_guard` and `raw_parent` are alive, and returned handles are wrapped in `OwnedHandle`.
        unsafe {
            CreateProcessW(
                None,
                Some(PWSTR(cmd_wide.as_mut_ptr())),
                None,
                None,
                req.inherit_handles,
                flags,
                None,
                dir_h.as_ref().map(|h| PCWSTR(h.as_ptr())).unwrap_or(PCWSTR::null()),
                &raw const si_ex.StartupInfo,
                &raw mut pi,
            )
        }
        .map_err(|e| map_win32_err(e, "CreateProcessW(EXTENDED_STARTUPINFO_PRESENT)"))?;

        let _child_proc = OwnedHandle(pi.hProcess);
        let _child_thread = OwnedHandle(pi.hThread);

        Ok(FromProcessResult {
            parent_pid: req.parent_pid,
            child_pid: pi.dwProcessId,
            child_tid: pi.dwThreadId,
            command_line: cmd_line,
        })
    }

    fn list_scheduled_tasks(&self, folder_path: &str) -> WinctlResult<Vec<AtNowTaskInfo>> {
        let _com = ComApartmentGuard::init(true)?;
        // SAFETY: COM is initialized via `_com`; instantiates `ITaskService`.
        let service: ITaskService = unsafe { CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER) }
            .map_err(|e| map_win32_err(e, "CoCreateInstance(TaskScheduler)"))?;
        let empty = OwnedVariant::empty();
        // SAFETY: Connects to local Task Scheduler service using empty `VARIANT` arguments.
        unsafe { service.Connect(empty.as_ref(), empty.as_ref(), empty.as_ref(), empty.as_ref()) }
            .map_err(|e| map_win32_err(e, "ITaskService::Connect"))?;

        // SAFETY: Queries Task Scheduler folder by valid `BSTR` path.
        let folder = unsafe { service.GetFolder(&BSTR::from(folder_path)) }
            .map_err(|e| map_win32_err(e, "ITaskService::GetFolder"))?;
        // SAFETY: Enumerates registered tasks (including hidden tasks) in `folder`.
        let collection =
            unsafe { folder.GetTasks(TASK_ENUM_HIDDEN.0) }.map_err(|e| map_win32_err(e, "ITaskFolder::GetTasks"))?;
        // SAFETY: Queries 1-based count of tasks in `collection`.
        let count = unsafe { collection.Count() }.map_err(|e| map_win32_err(e, "IRegisteredTaskCollection::Count"))?;

        let mut tasks = Vec::new();
        for idx in 1..=count {
            let v_idx = OwnedVariant::from_i32(idx);
            // SAFETY: `v_idx` is a valid 1-based `VT_I4` variant within `1..=count`.
            let task: IRegisteredTask = unsafe { collection.get_Item(v_idx.as_ref()) }
                .map_err(|e| map_win32_err(e, "IRegisteredTaskCollection::get_Item"))?;
            // SAFETY: Read-only COM property getters on valid `IRegisteredTask`.
            let name = unsafe { task.Name() }.map(|b| b.to_string()).unwrap_or_default();
            // SAFETY: Read-only COM property getter for task path.
            let path = unsafe { task.Path() }.map(|b| b.to_string()).unwrap_or_default();
            // SAFETY: Read-only COM property getter for task state.
            let state_raw = unsafe { task.State() }.unwrap_or(TASK_STATE_READY);
            let state = match state_raw {
                x if x == TASK_STATE_DISABLED => "Disabled",
                x if x == TASK_STATE_QUEUED => "Queued",
                x if x == TASK_STATE_READY => "Ready",
                x if x == TASK_STATE_RUNNING => "Running",
                _ => "Unknown",
            }
            .to_string();
            // SAFETY: Read-only COM property getter for enabled flag.
            let enabled = unsafe { task.Enabled() }.map(|b| b != VARIANT_FALSE).unwrap_or(false);
            // SAFETY: Read-only COM property getter for last task result code.
            let last_result = unsafe { task.LastTaskResult() }.unwrap_or(0);
            let command = extract_task_command(&task).unwrap_or_default();
            tasks.push(AtNowTaskInfo {
                task_name: name,
                folder: path,
                state,
                enabled,
                next_run: None,
                last_run: None,
                last_result,
                command,
            });
        }
        Ok(tasks)
    }

    fn schedule_task(&self, req: &AtNowTaskRequest) -> WinctlResult<AtNowScheduleResult> {
        req.validate()?;
        let _com = ComApartmentGuard::init(true)?;
        // SAFETY: COM is initialized via `_com`; instantiates `ITaskService`.
        let service: ITaskService = unsafe { CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER) }
            .map_err(|e| map_win32_err(e, "CoCreateInstance(TaskScheduler)"))?;
        let empty = OwnedVariant::empty();
        // SAFETY: Connects to local Task Scheduler service using empty `VARIANT` parameters.
        unsafe { service.Connect(empty.as_ref(), empty.as_ref(), empty.as_ref(), empty.as_ref()) }
            .map_err(|e| map_win32_err(e, "ITaskService::Connect"))?;

        // SAFETY: Opens target task folder on connected `service`.
        let folder = unsafe { service.GetFolder(&BSTR::from(req.folder_path.as_str())) }
            .map_err(|e| map_win32_err(e, "ITaskService::GetFolder"))?;
        // SAFETY: Creates blank `ITaskDefinition` COM object.
        let def: ITaskDefinition =
            unsafe { service.NewTask(0) }.map_err(|e| map_win32_err(e, "ITaskService::NewTask"))?;

        // SAFETY: Accesses principal sub-object of `def`.
        let principal: IPrincipal =
            unsafe { def.Principal() }.map_err(|e| map_win32_err(e, "ITaskDefinition::Principal"))?;
        let logon_type = if req.run_as_system {
            // SAFETY: Configures `SYSTEM` principal user ID via valid `BSTR`.
            unsafe { principal.SetUserId(&BSTR::from("SYSTEM")) }
                .map_err(|e| map_win32_err(e, "IPrincipal::SetUserId(SYSTEM)"))?;
            TASK_LOGON_SERVICE_ACCOUNT
        } else if req.interactive {
            TASK_LOGON_INTERACTIVE_TOKEN
        } else {
            TASK_LOGON_S4U
        };
        // SAFETY: Sets logon type on valid `IPrincipal`.
        unsafe { principal.SetLogonType(logon_type) }.map_err(|e| map_win32_err(e, "IPrincipal::SetLogonType"))?;
        // SAFETY: Sets run level on valid `IPrincipal`.
        unsafe {
            principal.SetRunLevel(if req.highest_privileges {
                TASK_RUNLEVEL_HIGHEST
            } else {
                TASK_RUNLEVEL_LUA
            })
        }
        .map_err(|e| map_win32_err(e, "IPrincipal::SetRunLevel"))?;

        let start_boundary = req.run_at.resolve_start_boundary(Local::now())?;
        // SAFETY: Accesses trigger collection on valid `def`.
        let triggers = unsafe { def.Triggers() }.map_err(|e| map_win32_err(e, "ITaskDefinition::Triggers"))?;
        // SAFETY: Appends a new `TASK_TRIGGER_TIME` trigger to `triggers`.
        let trigger: ITrigger = unsafe { triggers.Create(TASK_TRIGGER_TIME) }
            .map_err(|e| map_win32_err(e, "ITriggerCollection::Create(TASK_TRIGGER_TIME)"))?;
        let time_trigger: ITimeTrigger = trigger
            .cast()
            .map_err(|e| map_win32_err(e, "ITrigger::cast<ITimeTrigger>"))?;
        // SAFETY: Sets RFC3339 start boundary `BSTR` on `time_trigger`.
        unsafe { time_trigger.SetStartBoundary(&BSTR::from(start_boundary.as_str())) }
            .map_err(|e| map_win32_err(e, "ITimeTrigger::SetStartBoundary"))?;
        // SAFETY: Enables `time_trigger`.
        unsafe { time_trigger.SetEnabled(VARIANT_TRUE) }.map_err(|e| map_win32_err(e, "ITimeTrigger::SetEnabled"))?;

        // SAFETY: Accesses action collection on valid `def`.
        let actions = unsafe { def.Actions() }.map_err(|e| map_win32_err(e, "ITaskDefinition::Actions"))?;
        // SAFETY: Appends a new `TASK_ACTION_EXEC` action to `actions`.
        let action: IAction = unsafe { actions.Create(TASK_ACTION_EXEC) }
            .map_err(|e| map_win32_err(e, "IActionCollection::Create(TASK_ACTION_EXEC)"))?;
        let exec: IExecAction = action
            .cast()
            .map_err(|e| map_win32_err(e, "IAction::cast<IExecAction>"))?;
        // SAFETY: Populates executable path on `IExecAction`.
        unsafe { exec.SetPath(&BSTR::from(req.command.as_str())) }
            .map_err(|e| map_win32_err(e, "IExecAction::SetPath"))?;
        if let Some(ref a) = req.arguments {
            // SAFETY: Populates optional arguments on `IExecAction`.
            unsafe { exec.SetArguments(&BSTR::from(a.as_str())) }
                .map_err(|e| map_win32_err(e, "IExecAction::SetArguments"))?;
        }
        if let Some(ref wd) = req.working_dir {
            // SAFETY: Populates optional working directory on `IExecAction`.
            unsafe { exec.SetWorkingDirectory(&BSTR::from(wd.as_str())) }
                .map_err(|e| map_win32_err(e, "IExecAction::SetWorkingDirectory"))?;
        }

        // SAFETY: Registers `def` in `folder` with valid `BSTR` task name and empty optional `VARIANT` credentials.
        let registered = unsafe {
            folder.RegisterTaskDefinition(
                &BSTR::from(req.task_name.as_str()),
                &def,
                TASK_CREATE_OR_UPDATE.0,
                empty.as_ref(),
                empty.as_ref(),
                logon_type,
                empty.as_ref(),
            )
        }
        .map_err(|e| map_win32_err(e, "ITaskFolder::RegisterTaskDefinition"))?;

        // SAFETY: Queries state of newly registered task.
        let reg_state = unsafe { registered.State() };
        let state = match reg_state {
            Ok(s) if s == TASK_STATE_READY => "Ready".to_string(),
            Ok(s) if s == TASK_STATE_RUNNING => "Running".to_string(),
            Ok(s) if s == TASK_STATE_QUEUED => "Queued".to_string(),
            _ => "Registered".to_string(),
        };

        Ok(AtNowScheduleResult {
            task_name: req.task_name.clone(),
            folder: req.folder_path.clone(),
            start_boundary,
            state,
        })
    }

    fn delete_scheduled_task(&self, folder_path: &str, task_name: &str) -> WinctlResult<()> {
        let _com = ComApartmentGuard::init(true)?;
        // SAFETY: COM is initialized via `_com`; instantiates `ITaskService`.
        let service: ITaskService = unsafe { CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER) }
            .map_err(|e| map_win32_err(e, "CoCreateInstance(TaskScheduler)"))?;
        let empty = OwnedVariant::empty();
        // SAFETY: Connects to local Task Scheduler service.
        unsafe { service.Connect(empty.as_ref(), empty.as_ref(), empty.as_ref(), empty.as_ref()) }
            .map_err(|e| map_win32_err(e, "ITaskService::Connect"))?;

        // SAFETY: Opens target task folder by `BSTR` path.
        let folder = unsafe { service.GetFolder(&BSTR::from(folder_path)) }
            .map_err(|e| map_win32_err(e, "ITaskService::GetFolder"))?;
        // SAFETY: Deletes named task in `folder`.
        unsafe { folder.DeleteTask(&BSTR::from(task_name), 0) }
            .map_err(|e| map_win32_err(e, "ITaskFolder::DeleteTask"))?;
        Ok(())
    }
}

fn wait_and_read_exit_code(handle: HANDLE, timeout_ms: u32) -> WinctlResult<Option<u32>> {
    let bounded_ms = timeout_ms.clamp(1, MAX_WAIT_TIMEOUT_MS);
    // SAFETY: `handle` is a valid live process handle owned by caller's `OwnedHandle`.
    let status = unsafe { WaitForSingleObject(handle, bounded_ms) };
    if status == WAIT_TIMEOUT {
        return Err(WinctlError::win32(
            WAIT_TIMEOUT.0,
            format!("WaitForSingleObject(process) timed out after {bounded_ms}ms"),
        ));
    }
    if status != WAIT_OBJECT_0 {
        let code = if status == WAIT_FAILED {
            // SAFETY: Retrieves the thread's last Win32 error immediately after `WAIT_FAILED`.
            unsafe { GetLastError() }.0
        } else {
            status.0
        };
        return Err(WinctlError::win32(code, "WaitForSingleObject(process)"));
    }
    let mut code = 0u32;
    // SAFETY: Process handle is signaled (`WAIT_OBJECT_0`) and owned by caller's `OwnedHandle`.
    if unsafe { GetExitCodeProcess(handle, &raw mut code) }.is_ok() {
        Ok(Some(code))
    } else {
        Ok(None)
    }
}

fn extract_task_command(task: &IRegisteredTask) -> Option<String> {
    // SAFETY: Read-only COM navigation across `IRegisteredTask` -> `ITaskDefinition` -> `IActionCollection` -> `IExecAction`.
    let def = unsafe { task.Definition() }.ok()?;
    // SAFETY: Queries action collection from valid `def`.
    let actions = unsafe { def.Actions() }.ok()?;
    // SAFETY: Queries 1-based first action item if present.
    let first = unsafe { actions.get_Item(1) }.ok()?;
    let exec: IExecAction = first.cast().ok()?;
    let mut path_bstr = BSTR::new();
    // SAFETY: `path_bstr` is a valid stack `BSTR` out-pointer.
    unsafe { exec.Path(&raw mut path_bstr) }.ok()?;
    let mut args_bstr = BSTR::new();
    // SAFETY: `args_bstr` is a valid stack `BSTR` out-pointer.
    let _ = unsafe { exec.Arguments(&raw mut args_bstr) };
    let path_s = path_bstr.to_string();
    let args_s = args_bstr.to_string();
    if args_s.is_empty() {
        Some(path_s)
    } else {
        Some(format!("{path_s} {args_s}"))
    }
}

fn map_win32_status(code: u32, context: &str) -> WinctlError {
    if code == ERROR_ACCESS_DENIED.0 || code == ERROR_PRIVILEGE_NOT_HELD.0 {
        return WinctlError::PermissionDenied(format!("{context}: access denied (code {code})"));
    }
    WinctlError::win32(code, context)
}

fn split_registry_key(full: &str) -> WinctlResult<(HKEY, &str)> {
    let (hive, sub) = full
        .split_once('\\')
        .ok_or_else(|| WinctlError::InvalidInput(format!("registry path '{full}' missing hive prefix")))?;
    let root = match hive.to_ascii_uppercase().as_str() {
        "HKCU" | "HKEY_CURRENT_USER" => HKEY_CURRENT_USER,
        "HKLM" | "HKEY_LOCAL_MACHINE" => HKEY_LOCAL_MACHINE,
        "HKCR" | "HKEY_CLASSES_ROOT" => HKEY_CLASSES_ROOT,
        "HKU" | "HKEY_USERS" => HKEY_USERS,
        other => {
            return Err(WinctlError::InvalidInput(format!(
                "unsupported registry hive '{other}'"
            )));
        }
    };
    Ok((root, sub))
}

fn encode_registry_bytes(
    kind: RegValueKind,
    data: &str,
) -> WinctlResult<(windows::Win32::System::Registry::REG_VALUE_TYPE, Vec<u8>)> {
    match kind {
        RegValueKind::Sz => {
            let bytes = to_wide_null(data).into_iter().flat_map(u16::to_le_bytes).collect();
            Ok((REG_SZ, bytes))
        }
        RegValueKind::ExpandSz => {
            let bytes = to_wide_null(data).into_iter().flat_map(u16::to_le_bytes).collect();
            Ok((REG_EXPAND_SZ, bytes))
        }
        RegValueKind::Dword => {
            let val: u32 = if let Some(hex) = data.strip_prefix("0x").or_else(|| data.strip_prefix("0X")) {
                u32::from_str_radix(hex, 16)
            } else {
                data.parse()
            }
            .map_err(|_| WinctlError::ParseError(format!("invalid DWORD value '{data}'")))?;
            Ok((REG_DWORD, val.to_le_bytes().to_vec()))
        }
        RegValueKind::Qword => {
            let val: u64 = if let Some(hex) = data.strip_prefix("0x").or_else(|| data.strip_prefix("0X")) {
                u64::from_str_radix(hex, 16)
            } else {
                data.parse()
            }
            .map_err(|_| WinctlError::ParseError(format!("invalid QWORD value '{data}'")))?;
            Ok((REG_QWORD, val.to_le_bytes().to_vec()))
        }
        RegValueKind::Binary => {
            let trimmed = data.trim();
            let stripped = trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
                .unwrap_or(trimmed);
            let cleaned: String = stripped
                .chars()
                .filter(|c| !c.is_ascii_whitespace() && *c != ',' && *c != '-')
                .collect();
            if !cleaned.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err(WinctlError::ParseError(format!(
                    "invalid binary hex character in '{data}'"
                )));
            }
            if !cleaned.len().is_multiple_of(2) {
                return Err(WinctlError::ParseError(
                    "binary hex string must have even length".to_string(),
                ));
            }
            let mut out = Vec::with_capacity(cleaned.len() / 2);
            for i in (0..cleaned.len()).step_by(2) {
                let b = u8::from_str_radix(&cleaned[i..i + 2], 16)
                    .map_err(|_| WinctlError::ParseError("invalid hex byte".to_string()))?;
                out.push(b);
            }
            Ok((REG_BINARY, out))
        }
        RegValueKind::MultiSz => {
            let mut units = Vec::new();
            for part in data.split('|') {
                units.extend(part.encode_utf16());
                units.push(0);
            }
            units.push(0);
            Ok((REG_MULTI_SZ, units.into_iter().flat_map(u16::to_le_bytes).collect()))
        }
    }
}

fn parse_usize_handle(raw: &str) -> WinctlResult<usize> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X")) {
        usize::from_str_radix(hex, 16)
    } else {
        trimmed.parse::<usize>()
    }
    .map_err(|_| WinctlError::InvalidInput(format!("invalid HWND value '{raw}'")))
}

struct EnumWindowsState {
    only_visible: bool,
    hwnds: Vec<HWND>,
}

// SAFETY: Win32 `WNDENUMPROC` callback invoked synchronously during `EnumWindows` with `lparam` pointing to `EnumWindowsState`.
unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam.0` points to `state` on `enumerate_top_level_windows`'s stack frame.
    let state = unsafe { &mut *(lparam.0 as *mut EnumWindowsState) };
    // SAFETY: Read-only visibility query on `hwnd`.
    let is_vis = unsafe { IsWindowVisible(hwnd) }.as_bool();
    if !state.only_visible || is_vis {
        state.hwnds.push(hwnd);
    }
    BOOL::from(true)
}

fn enumerate_top_level_windows(only_visible: bool) -> WinctlResult<Vec<HWND>> {
    let mut state = EnumWindowsState {
        only_visible,
        hwnds: Vec::new(),
    };
    let lparam = LPARAM((&raw mut state) as isize);
    // SAFETY: Resets thread-local Win32 error prior to `EnumWindows`.
    unsafe { SetLastError(ERROR_SUCCESS) };
    // SAFETY: `state` outlives the synchronous `EnumWindows` call.
    unsafe { EnumWindows(Some(enum_windows_proc), lparam) }.map_err(|e| map_win32_err(e, "EnumWindows"))?;
    Ok(state.hwnds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_registry_encoding_strips_0x_prefix_and_rejects_bad_hex() {
        let (kind, bytes) = encode_registry_bytes(RegValueKind::Binary, "0xdeadbeef").unwrap();
        assert_eq!(kind, REG_BINARY);
        assert_eq!(bytes, vec![0xde, 0xad, 0xbe, 0xef]);

        let (_, single) = encode_registry_bytes(RegValueKind::Binary, "0X0a").unwrap();
        assert_eq!(single, vec![0x0a]);

        assert!(encode_registry_bytes(RegValueKind::Binary, "0x0").is_err());
        assert!(encode_registry_bytes(RegValueKind::Binary, "0xzz").is_err());
    }

    #[test]
    fn win32_backend_rejects_nonzero_setvolume_device_and_zero_hwnd() {
        let backend = Win32CmdBackend::new();
        assert!(matches!(
            backend.execute_script(&ScriptCommand::SetVolume {
                device: 1,
                left: 1000,
                right: 1000
            }),
            Err(WinctlError::InvalidInput(_))
        ));
        assert!(matches!(
            backend.execute_script(&ScriptCommand::Win {
                action: WinAction::Show,
                find_by: WinSelector::Handle,
                target: "0".to_string(),
                extra: None
            }),
            Err(WinctlError::InvalidInput(_))
        ));
    }
}
