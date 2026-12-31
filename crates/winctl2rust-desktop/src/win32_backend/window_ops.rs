use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::size_of;
use std::path::Path;

use winctl2rust_core::{WinctlError, WinctlResult};
use windows::Win32::Foundation::{COLORREF, ERROR_SUCCESS, HWND, LPARAM, MAX_PATH, RECT, SetLastError, WPARAM};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, FindWindowExW, GA_PARENT, GWL_EXSTYLE, GWL_STYLE, GetAncestor, GetClassNameW,
    GetDesktopWindow, GetDlgCtrlID, GetLayeredWindowAttributes, GetWindowLongPtrW, GetWindowPlacement, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, HWND_MESSAGE, HWND_NOTOPMOST, HWND_TOPMOST,
    IsWindow, IsWindowVisible, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, MoveWindow, PostMessageW, SW_HIDE,
    SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_NOZORDER, SetForegroundWindow, SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, SetWindowTextW,
    ShowWindow, WINDOWPLACEMENT, WM_CLOSE, WS_EX_LAYERED, WS_EX_TOPMOST,
};
use windows::core::{BOOL, HSTRING, PWSTR};

use super::guards::{OwnedHandle, create_ephemeral_probe_hwnd, map_win32_err};
use crate::backend::{
    TopWindowInfo, TreeControlOp, TreeWindowNode, WindowControlResult, WindowListerOp, WindowPropInfo, WindowPropOp,
    format_hwnd,
};

const MAX_PROP_WINDOWS: usize = 4096;
const MAX_PROP_CHILDREN_PER_PARENT: usize = 256;
const MAX_TREE_NODES: usize = 4096;

pub(super) fn hwnd_to_u64(hwnd: HWND) -> u64 {
    hwnd.0 as usize as u64
}

pub(super) fn u64_to_hwnd(val: u64) -> WinctlResult<HWND> {
    if val == 0 {
        return Err(WinctlError::InvalidInput("hwnd must be non-zero".to_string()));
    }
    let hwnd = HWND(usize::try_from(val).unwrap_or(0) as *mut c_void);
    // SAFETY: `IsWindow` safely validates any arbitrary `HWND` value without dereferencing user pointers.
    let valid = unsafe { IsWindow(Some(hwnd)) }.as_bool();
    if !valid {
        return Err(WinctlError::InvalidInput(format!(
            "window {} does not exist",
            format_hwnd(val)
        )));
    }
    Ok(hwnd)
}

pub(super) fn read_window_text(hwnd: HWND) -> String {
    // SAFETY: `GetWindowTextLengthW` safely queries window title length for `hwnd`.
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; (len as usize).saturating_add(2).min(4096)];
    // SAFETY: `buf` is a valid writable UTF-16 slice whose length is passed directly by the slice wrapper.
    let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if copied <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..copied as usize])
}

pub(super) fn read_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: `buf` is a stack-allocated writable UTF-16 slice of 256 elements.
    let copied = unsafe { GetClassNameW(hwnd, &mut buf) };
    if copied <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..copied as usize])
}

pub(super) fn process_image_name(pid: u32, cache: &mut HashMap<u32, String>) -> String {
    if pid == 0 {
        return String::new();
    }
    if let Some(cached) = cache.get(&pid) {
        return cached.clone();
    }
    // SAFETY: `OpenProcess` with `PROCESS_QUERY_LIMITED_INFORMATION` opens a read-only handle wrapped in `OwnedHandle`.
    let name = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(h) => {
            let _guard = OwnedHandle(h);
            let mut buf = [0u16; MAX_PATH as usize];
            let mut size = u32::try_from(buf.len()).unwrap_or(u32::MAX);
            // SAFETY: `h` is a live process handle and `buf` has capacity `size` UTF-16 units.
            if unsafe { QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &raw mut size) }
                .is_ok()
            {
                let full = String::from_utf16_lossy(&buf[..size as usize]);
                Path::new(&full)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or(full)
            } else {
                String::new()
            }
        }
        Err(_) => String::new(),
    };
    cache.insert(pid, name.clone());
    name
}

pub(super) fn enum_top_level_hwnds() -> WinctlResult<Vec<HWND>> {
    // SAFETY: Win32 `WNDENUMPROC` invoked synchronously during `EnumWindows` with `lparam` pointing to `hwnds`.
    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam.0` was created from `&mut hwnds as *mut Vec<HWND>` on the same stack frame and is accessed sequentially.
        let out = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
        out.push(hwnd);
        BOOL(1)
    }

    let mut hwnds: Vec<HWND> = Vec::new();
    // SAFETY: Resets thread-local Win32 last-error code prior to `EnumWindows`.
    unsafe { SetLastError(ERROR_SUCCESS) };
    // SAFETY: `callback` only accesses `hwnds` synchronously before `EnumWindows` returns.
    let enum_res = unsafe { EnumWindows(Some(callback), LPARAM((&raw mut hwnds) as isize)) };
    if enum_res.is_err() || hwnds.is_empty() {
        let mut seen: HashSet<usize> = hwnds.iter().map(|h| h.0 as usize).collect();
        let mut prev: Option<HWND> = None;
        for _ in 0..MAX_PROP_WINDOWS {
            // SAFETY: Enumerates message-only windows under `HWND_MESSAGE` with optional `prev` sibling handle.
            let next = unsafe { FindWindowExW(Some(HWND_MESSAGE), prev, None, None) };
            match next {
                Ok(child) if !child.0.is_null() => {
                    if !seen.insert(child.0 as usize) {
                        break;
                    }
                    hwnds.push(child);
                    prev = Some(child);
                }
                _ => break,
            }
        }
        // SAFETY: `GetDesktopWindow` queries the desktop window handle for the current session.
        let desk = unsafe { GetDesktopWindow() };
        if !desk.0.is_null() {
            // SAFETY: `IsWindow` safely checks whether `desk` is a valid window handle.
            let desk_valid = unsafe { IsWindow(Some(desk)) }.as_bool();
            if desk_valid && seen.insert(desk.0 as usize) {
                hwnds.push(desk);
            }
        }
    }
    Ok(hwnds)
}

pub(super) fn enum_child_hwnds_bounded(parent: HWND, limit: usize) -> Vec<HWND> {
    struct ChildEnumState {
        out: Vec<HWND>,
        limit: usize,
    }

    // SAFETY: Win32 `WNDENUMPROC` invoked synchronously during `EnumChildWindows` with `lparam` pointing to `state`.
    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if lparam.0 == 0 {
            return BOOL(0);
        }
        // SAFETY: `lparam.0` is a valid non-null pointer to `ChildEnumState` living on the caller's stack frame.
        let state = unsafe { &mut *(lparam.0 as *mut ChildEnumState) };
        if state.out.len() >= state.limit {
            return BOOL(0);
        }
        state.out.push(hwnd);
        if state.out.len() >= state.limit {
            BOOL(0)
        } else {
            BOOL(1)
        }
    }

    if limit == 0 {
        return Vec::new();
    }
    let mut state = ChildEnumState { out: Vec::new(), limit };
    // SAFETY: `state` outlives the synchronous `EnumChildWindows` call and is only borrowed inside `callback`.
    let _ = unsafe { EnumChildWindows(Some(parent), Some(callback), LPARAM((&raw mut state) as isize)) };
    state.out
}

pub(super) fn enum_direct_or_descendant_hwnds(parent: HWND) -> Vec<HWND> {
    enum_child_hwnds_bounded(parent, MAX_TREE_NODES)
}

pub(super) fn query_window_opacity(hwnd: HWND, ex_style: u64) -> u8 {
    if (ex_style & (WS_EX_LAYERED.0 as u64)) == 0 {
        return 255;
    }
    let mut alpha = 255u8;
    let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
    // SAFETY: `alpha` and `flags` are valid stack out-pointers for `GetLayeredWindowAttributes`.
    let res = unsafe { GetLayeredWindowAttributes(hwnd, None, Some(&raw mut alpha), Some(&raw mut flags)) };
    if res.is_ok() && (flags.0 & LWA_ALPHA.0) != 0 {
        alpha
    } else {
        255
    }
}

fn collect_window_prop_info(hwnd: HWND, proc_cache: &mut HashMap<u32, String>) -> WindowPropInfo {
    let mut pid = 0u32;
    // SAFETY: `pid` is a valid stack `u32` out-pointer for `GetWindowThreadProcessId`.
    let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
    let process_name = process_image_name(pid, proc_cache);
    let title = read_window_text(hwnd);
    let class_name = read_class_name(hwnd);
    // SAFETY: Read-only Win32 window state queries on `hwnd`.
    let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
    // SAFETY: Read-only Win32 window enabled query on `hwnd`.
    let enabled = unsafe { IsWindowEnabled(hwnd) }.as_bool();
    // SAFETY: Read-only style query on `hwnd`.
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u64;
    // SAFETY: Read-only extended style query on `hwnd`.
    let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u64;
    let topmost = (ex_style & (WS_EX_TOPMOST.0 as u64)) != 0;
    // SAFETY: Read-only parent handle query on `hwnd`.
    let parent_hwnd = hwnd_to_u64(unsafe { GetAncestor(hwnd, GA_PARENT) });
    let mut rect = RECT::default();
    // SAFETY: `rect` is a valid writable `RECT` out-pointer.
    let _ = unsafe { GetWindowRect(hwnd, &raw mut rect) };
    let opacity = query_window_opacity(hwnd, ex_style);

    WindowPropInfo {
        hwnd: hwnd_to_u64(hwnd),
        title,
        class_name,
        pid,
        tid,
        process_name,
        visible,
        enabled,
        topmost,
        style,
        ex_style,
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
        parent_hwnd,
        opacity,
    }
}

pub(super) fn resolve_window_depth_with<F>(child_id: u64, depth_cache: &mut HashMap<u64, u32>, mut parent_of: F) -> u32
where
    F: FnMut(u64) -> u64,
{
    if let Some(&cached) = depth_cache.get(&child_id) {
        return cached;
    }
    let mut chain = vec![child_id];
    let mut visited = HashSet::from([child_id]);
    let mut cur = child_id;
    let mut base_depth = None;

    for _ in 0..64 {
        let parent = parent_of(cur);
        if parent == 0 || parent == cur {
            break;
        }
        if let Some(&known) = depth_cache.get(&parent) {
            base_depth = Some(known);
            break;
        }
        if !visited.insert(parent) {
            break;
        }
        chain.push(parent);
        cur = parent;
    }

    let base = base_depth.unwrap_or(0);
    let len = u32::try_from(chain.len()).unwrap_or(u32::MAX);
    for (idx, hwnd_id) in chain.iter().enumerate() {
        let depth = base + (len - u32::try_from(idx).unwrap_or(u32::MAX));
        depth_cache.insert(*hwnd_id, depth);
    }
    depth_cache[&child_id]
}

pub(super) fn list_window_props_impl() -> WinctlResult<Vec<WindowPropInfo>> {
    let mut hwnds = enum_top_level_hwnds()?;
    let _probe_guard = if hwnds.is_empty() {
        let guard = create_ephemeral_probe_hwnd();
        if let Some(ref owned) = guard {
            hwnds.push(owned.0);
        }
        guard
    } else {
        None
    };
    let mut proc_cache = HashMap::new();
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(hwnds.len());

    for &hwnd in &hwnds {
        if out.len() >= MAX_PROP_WINDOWS {
            break;
        }
        let hwnd_val = hwnd_to_u64(hwnd);
        if !seen.insert(hwnd_val) {
            continue;
        }
        out.push(collect_window_prop_info(hwnd, &mut proc_cache));
    }

    for hwnd in hwnds {
        if out.len() >= MAX_PROP_WINDOWS {
            break;
        }
        let remaining = MAX_PROP_WINDOWS - out.len();
        let child_cap = MAX_PROP_CHILDREN_PER_PARENT.min(remaining);
        for child in enum_child_hwnds_bounded(hwnd, child_cap) {
            if out.len() >= MAX_PROP_WINDOWS {
                break;
            }
            let child_val = hwnd_to_u64(child);
            if !seen.insert(child_val) {
                continue;
            }
            out.push(collect_window_prop_info(child, &mut proc_cache));
        }
    }
    Ok(out)
}

pub(super) fn control_window_prop_impl(hwnd_val: u64, op: &WindowPropOp) -> WinctlResult<WindowControlResult> {
    let hwnd = u64_to_hwnd(hwnd_val)?;
    let op_name = match op {
        WindowPropOp::Show => {
            // SAFETY: `hwnd` was validated via `IsWindow` in `u64_to_hwnd`.
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
            "show"
        }
        WindowPropOp::Hide => {
            // SAFETY: `hwnd` was validated via `IsWindow` in `u64_to_hwnd`.
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            "hide"
        }
        WindowPropOp::Enable => {
            // SAFETY: `hwnd` was validated via `IsWindow` in `u64_to_hwnd`.
            unsafe {
                let _ = EnableWindow(hwnd, true);
            }
            "enable"
        }
        WindowPropOp::Disable => {
            // SAFETY: `hwnd` was validated via `IsWindow` in `u64_to_hwnd`.
            unsafe {
                let _ = EnableWindow(hwnd, false);
            }
            "disable"
        }
        WindowPropOp::Topmost => {
            // SAFETY: `hwnd` is a validated window handle; `SetWindowPos` updates z-order flags only.
            unsafe {
                SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                )
            }
            .map_err(|e| map_win32_err(e, "SetWindowPos(HWND_TOPMOST)"))?;
            "topmost"
        }
        WindowPropOp::Untopmost => {
            // SAFETY: `hwnd` is a validated window handle; `SetWindowPos` updates z-order flags only.
            unsafe {
                SetWindowPos(
                    hwnd,
                    Some(HWND_NOTOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                )
            }
            .map_err(|e| map_win32_err(e, "SetWindowPos(HWND_NOTOPMOST)"))?;
            "untopmost"
        }
        WindowPropOp::Close => {
            // SAFETY: Asynchronously posts `WM_CLOSE` to validated `hwnd`.
            unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) }
                .map_err(|e| map_win32_err(e, "PostMessageW(WM_CLOSE)"))?;
            "close"
        }
        WindowPropOp::SetOpacity { opacity } => {
            // SAFETY: Queries extended window style bits for validated `hwnd`.
            let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
            if (ex & (WS_EX_LAYERED.0 as isize)) == 0 {
                // SAFETY: Enables `WS_EX_LAYERED` on validated `hwnd` prior to setting alpha attributes.
                unsafe {
                    SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | (WS_EX_LAYERED.0 as isize));
                }
            }
            // SAFETY: `hwnd` has `WS_EX_LAYERED` set and `opacity` is a valid `u8` alpha value.
            unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), *opacity, LWA_ALPHA) }
                .map_err(|e| map_win32_err(e, "SetLayeredWindowAttributes"))?;
            // SAFETY: Triggers frame refresh on validated `hwnd` without moving, resizing, or activating it.
            let _ = unsafe {
                SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED | SWP_NOACTIVATE,
                )
            };
            "set_opacity"
        }
    };

    Ok(WindowControlResult {
        hwnd: hwnd_val,
        hwnd_hex: format_hwnd(hwnd_val),
        operation: op_name.to_string(),
        message: format!("Applied '{op_name}' to {}", format_hwnd(hwnd_val)),
    })
}

pub(super) fn list_top_windows_impl() -> WinctlResult<Vec<TopWindowInfo>> {
    let mut hwnds = enum_top_level_hwnds()?;
    let _probe_guard = if hwnds.is_empty() {
        let guard = create_ephemeral_probe_hwnd();
        if let Some(ref owned) = guard {
            hwnds.push(owned.0);
        }
        guard
    } else {
        None
    };
    let mut proc_cache = HashMap::new();
    let mut out = Vec::with_capacity(hwnds.len());

    for hwnd in hwnds {
        let mut pid = 0u32;
        // SAFETY: `pid` is a valid stack `u32` out-pointer for `GetWindowThreadProcessId`.
        let _ = unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
        let process_name = process_image_name(pid, &mut proc_cache);
        let title = read_window_text(hwnd);
        let class_name = read_class_name(hwnd);
        // SAFETY: Read-only visibility query on `hwnd`.
        let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();

        let mut placement = WINDOWPLACEMENT {
            length: u32::try_from(size_of::<WINDOWPLACEMENT>()).unwrap_or(u32::MAX),
            ..Default::default()
        };
        // SAFETY: `placement` has `length` initialized to `size_of::<WINDOWPLACEMENT>()` and is writable.
        let _ = unsafe { GetWindowPlacement(hwnd, &raw mut placement) };
        let minimized = placement.showCmd == (SW_MINIMIZE.0 as u32) || placement.showCmd == 2 || placement.showCmd == 6;
        let maximized = placement.showCmd == (SW_MAXIMIZE.0 as u32);
        let state = if !visible {
            "Hidden"
        } else if minimized {
            "Minimized"
        } else if maximized {
            "Maximized"
        } else {
            "Normal"
        }
        .to_string();

        let mut rect = RECT::default();
        // SAFETY: `rect` is a valid stack `RECT` out-pointer.
        let _ = unsafe { GetWindowRect(hwnd, &raw mut rect) };

        out.push(TopWindowInfo {
            hwnd: hwnd_to_u64(hwnd),
            title,
            class_name,
            pid,
            process_name,
            state,
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
            visible,
            minimized,
            maximized,
        });
    }
    Ok(out)
}

pub(super) fn control_top_window_impl(hwnd_val: u64, op: &WindowListerOp) -> WinctlResult<WindowControlResult> {
    let hwnd = u64_to_hwnd(hwnd_val)?;
    let op_name = match op {
        WindowListerOp::Minimize => {
            // SAFETY: `hwnd` was validated via `IsWindow` in `u64_to_hwnd`.
            unsafe {
                let _ = ShowWindow(hwnd, SW_MINIMIZE);
            }
            "minimize"
        }
        WindowListerOp::Maximize => {
            // SAFETY: `hwnd` was validated via `IsWindow` in `u64_to_hwnd`.
            unsafe {
                let _ = ShowWindow(hwnd, SW_MAXIMIZE);
            }
            "maximize"
        }
        WindowListerOp::Restore => {
            // SAFETY: `hwnd` was validated via `IsWindow` in `u64_to_hwnd`.
            unsafe {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            "restore"
        }
        WindowListerOp::Close => {
            // SAFETY: Asynchronously posts `WM_CLOSE` to validated `hwnd`.
            unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) }
                .map_err(|e| map_win32_err(e, "PostMessageW(WM_CLOSE)"))?;
            "close"
        }
        WindowListerOp::Focus => {
            // SAFETY: Restores validated `hwnd`.
            unsafe {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            // SAFETY: Requests foreground focus for validated `hwnd`.
            unsafe {
                let _ = SetForegroundWindow(hwnd);
            }
            "focus"
        }
    };

    Ok(WindowControlResult {
        hwnd: hwnd_val,
        hwnd_hex: format_hwnd(hwnd_val),
        operation: op_name.to_string(),
        message: format!("Applied '{op_name}' to {}", format_hwnd(hwnd_val)),
    })
}

pub(super) fn list_window_tree_impl() -> WinctlResult<Vec<TreeWindowNode>> {
    let mut tops = enum_top_level_hwnds()?;
    let _probe_guard = if tops.is_empty() {
        let guard = create_ephemeral_probe_hwnd();
        if let Some(ref owned) = guard {
            tops.push(owned.0);
        }
        guard
    } else {
        None
    };
    let mut nodes = Vec::new();
    let mut seen = HashSet::new();
    let mut depth_cache = HashMap::new();

    for top in tops {
        if nodes.len() >= MAX_TREE_NODES {
            break;
        }
        let top_id = hwnd_to_u64(top);
        if !seen.insert(top_id) {
            continue;
        }
        depth_cache.insert(top_id, 0);
        let mut pid = 0u32;
        // SAFETY: `pid` is a valid stack `u32` out-pointer.
        let _ = unsafe { GetWindowThreadProcessId(top, Some(&raw mut pid)) };
        let mut rect = RECT::default();
        // SAFETY: `rect` is a valid stack `RECT` out-pointer.
        let _ = unsafe { GetWindowRect(top, &raw mut rect) };
        // SAFETY: Read-only control ID, visibility, and enabled queries on `top`.
        let control_id = unsafe { GetDlgCtrlID(top) }.max(0) as u32;
        // SAFETY: Read-only visibility query on `top`.
        let visible = unsafe { IsWindowVisible(top) }.as_bool();
        // SAFETY: Read-only enabled query on `top`.
        let enabled = unsafe { IsWindowEnabled(top) }.as_bool();

        nodes.push(TreeWindowNode {
            hwnd: top_id,
            parent_hwnd: 0,
            depth: 0,
            control_id,
            class_name: read_class_name(top),
            text: read_window_text(top),
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
            visible,
            enabled,
            pid,
        });

        let children = enum_direct_or_descendant_hwnds(top);
        for child in children {
            if nodes.len() >= MAX_TREE_NODES {
                break;
            }
            let child_id = hwnd_to_u64(child);
            if !seen.insert(child_id) {
                continue;
            }
            // SAFETY: Read-only parent query on `child`.
            let parent_hwnd = hwnd_to_u64(unsafe { GetAncestor(child, GA_PARENT) });
            // SAFETY: Validates that `child` still exists before querying attributes.
            let child_is_win = unsafe { IsWindow(Some(child)) }.as_bool();
            if parent_hwnd == 0 || !child_is_win {
                continue;
            }
            let depth = resolve_window_depth_with(child_id, &mut depth_cache, |id| {
                if id == child_id {
                    parent_hwnd
                } else {
                    // SAFETY: `GetAncestor` safely returns null if the intermediate `HWND` is no longer valid.
                    hwnd_to_u64(unsafe {
                        GetAncestor(HWND(usize::try_from(id).unwrap_or(0) as *mut c_void), GA_PARENT)
                    })
                }
            });
            let mut cpid = 0u32;
            // SAFETY: `cpid` is a valid stack `u32` out-pointer.
            let _ = unsafe { GetWindowThreadProcessId(child, Some(&raw mut cpid)) };
            let mut crect = RECT::default();
            // SAFETY: `crect` is a valid stack `RECT` out-pointer.
            let _ = unsafe { GetWindowRect(child, &raw mut crect) };
            // SAFETY: Read-only control ID query on `child`.
            let child_ctrl_id = unsafe { GetDlgCtrlID(child) }.max(0) as u32;
            // SAFETY: Read-only visibility query on `child`.
            let child_visible = unsafe { IsWindowVisible(child) }.as_bool();
            // SAFETY: Read-only enabled query on `child`.
            let child_enabled = unsafe { IsWindowEnabled(child) }.as_bool();

            nodes.push(TreeWindowNode {
                hwnd: child_id,
                parent_hwnd,
                depth,
                control_id: child_ctrl_id,
                class_name: read_class_name(child),
                text: read_window_text(child),
                left: crect.left,
                top: crect.top,
                right: crect.right,
                bottom: crect.bottom,
                visible: child_visible,
                enabled: child_enabled,
                pid: cpid,
            });
        }
    }
    Ok(nodes)
}

pub(super) fn control_tree_window_impl(hwnd_val: u64, op: &TreeControlOp) -> WinctlResult<WindowControlResult> {
    let hwnd = u64_to_hwnd(hwnd_val)?;
    let op_name = match op {
        TreeControlOp::SetText { text } => {
            let wide = HSTRING::from(text.as_str());
            // SAFETY: `hwnd` is validated and `wide` is a NUL-terminated UTF-16 `HSTRING`.
            unsafe { SetWindowTextW(hwnd, &wide) }.map_err(|e| map_win32_err(e, "SetWindowTextW"))?;
            "set_text"
        }
        TreeControlOp::Resize { width, height } => {
            if *width <= 0 || *height <= 0 {
                return Err(WinctlError::InvalidInput(
                    "width and height must be positive".to_string(),
                ));
            }
            let mut rect = RECT::default();
            // SAFETY: `rect` is a valid writable `RECT` out-pointer for validated `hwnd`.
            unsafe { GetWindowRect(hwnd, &raw mut rect) }.map_err(|e| map_win32_err(e, "GetWindowRect"))?;
            // SAFETY: Moves/resizes validated `hwnd` to positive dimensions while preserving top-left position.
            unsafe { MoveWindow(hwnd, rect.left, rect.top, *width, *height, true) }
                .map_err(|e| map_win32_err(e, "MoveWindow"))?;
            "resize"
        }
        TreeControlOp::Move { x, y } => {
            let mut rect = RECT::default();
            // SAFETY: `rect` is a valid writable `RECT` out-pointer for validated `hwnd`.
            unsafe { GetWindowRect(hwnd, &raw mut rect) }.map_err(|e| map_win32_err(e, "GetWindowRect"))?;
            let w = rect.right.saturating_sub(rect.left).max(1);
            let h = rect.bottom.saturating_sub(rect.top).max(1);
            // SAFETY: Moves validated `hwnd` while preserving current width and height.
            unsafe { MoveWindow(hwnd, *x, *y, w, h, true) }.map_err(|e| map_win32_err(e, "MoveWindow"))?;
            "move"
        }
        TreeControlOp::Show => {
            // SAFETY: `hwnd` was validated via `IsWindow` in `u64_to_hwnd`.
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
            "show"
        }
        TreeControlOp::Hide => {
            // SAFETY: `hwnd` was validated via `IsWindow` in `u64_to_hwnd`.
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            "hide"
        }
    };

    Ok(WindowControlResult {
        hwnd: hwnd_val,
        hwnd_hex: format_hwnd(hwnd_val),
        operation: op_name.to_string(),
        message: format!("Applied '{op_name}' to {}", format_hwnd(hwnd_val)),
    })
}
