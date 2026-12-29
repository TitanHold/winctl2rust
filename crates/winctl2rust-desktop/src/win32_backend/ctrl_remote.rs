use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::size_of;

use winctl2rust_core::{WinctlError, WinctlResult};
use windows::Win32::Foundation::{
    ERROR_SUCCESS, ERROR_TIMEOUT, GetLastError, HANDLE, HWND, LPARAM, SetLastError, WPARAM,
};
use windows::Win32::System::Diagnostics::Debug::{ReadProcessMemory, WriteProcessMemory};
use windows::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAllocEx};
use windows::Win32::System::Threading::{
    IsWow64Process, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_OPERATION, PROCESS_VM_READ,
    PROCESS_VM_WRITE,
};
use windows::Win32::UI::Controls::{
    HDI_TEXT, HDITEMW, HDM_GETITEMCOUNT, HDM_GETITEMW, HTREEITEM, LVIF_TEXT, LVITEMW, LVM_GETHEADER, LVM_GETITEMCOUNT,
    LVM_GETITEMW, TVGN_CHILD, TVGN_NEXT, TVGN_ROOT, TVIF_TEXT, TVITEMW, TVM_GETITEMW, TVM_GETNEXTITEM,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CB_GETCOUNT, CB_GETLBTEXT, CB_GETLBTEXTLEN, CBS_HASSTRINGS, CBS_OWNERDRAWFIXED, CBS_OWNERDRAWVARIABLE, GWL_STYLE,
    GetWindowLongW, GetWindowThreadProcessId, LB_GETCOUNT, LB_GETTEXT, LB_GETTEXTLEN, LBS_HASSTRINGS,
    LBS_OWNERDRAWFIXED, LBS_OWNERDRAWVARIABLE, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_GETTEXT, WM_GETTEXTLENGTH,
};
use windows::core::{BOOL, PWSTR};

use super::guards::{OwnedHandle, OwnedVirtualAlloc};
use super::window_ops::{
    enum_direct_or_descendant_hwnds, enum_top_level_hwnds, hwnd_to_u64, process_image_name, read_class_name,
};
use crate::backend::CtrlExportItem;
use crate::ctrl_export::{
    HdItemW32, LvItemW32, TvItemW32, WPM_CTRL_EXPORT_MARKER, decode_utf16_nul_terminated,
    is_supported_ctrl_export_class, wow64_handle_to_u32, wow64_ptr_to_u32,
};

const MAX_CTRL_EXPORT_ITEMS_PER_CONTROL: usize = 250;

fn is_target_wow64_32bit(hprocess: HANDLE) -> bool {
    let mut target_wow64 = BOOL(0);
    // SAFETY: `hprocess` is a valid opened process handle and `target_wow64` is a stack `BOOL` out-pointer.
    let res = unsafe { IsWow64Process(hprocess, &mut target_wow64) };
    if res.is_err() {
        return false;
    }
    target_wow64.as_bool() && size_of::<usize>() == 8
}

fn send_msg_timeout(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<usize> {
    let mut res: usize = 0;
    // SAFETY: Bounded 250ms `SendMessageTimeoutW` with `SMTO_ABORTIFHUNG` and stack out-pointer `res`.
    let lres = unsafe { SendMessageTimeoutW(hwnd, msg, wparam, lparam, SMTO_ABORTIFHUNG, 250, Some(&mut res)) };
    if lres.0 != 0 { Some(res) } else { None }
}

fn read_remote_listview_text(
    hprocess: HANDLE,
    hwnd: HWND,
    row: i32,
    col: i32,
    wow64_32bit: bool,
) -> WinctlResult<Option<String>> {
    const TEXT_CHARS: usize = 512;
    let text_bytes = TEXT_CHARS * size_of::<u16>();
    let struct_bytes = if wow64_32bit {
        size_of::<LvItemW32>()
    } else {
        size_of::<LVITEMW>()
    };
    let total_bytes = struct_bytes + text_bytes;
    // SAFETY: Allocates temporary read-write page in target `hprocess` strictly for `LVM_GETITEMW` marshaling (no `PAGE_EXECUTE`).
    let remote = unsafe { VirtualAllocEx(hprocess, None, total_bytes, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) };
    if remote.is_null() {
        return Ok(None);
    }
    let mut alloc_guard = OwnedVirtualAlloc {
        process: hprocess,
        addr: remote,
    };
    let remote_addr = remote as usize;
    let remote_text = remote_addr
        .checked_add(struct_bytes)
        .ok_or_else(|| WinctlError::InvalidInput("remote ListView buffer address overflow".to_string()))?;

    let write_ok = if wow64_32bit {
        let _ = wow64_ptr_to_u32(remote_addr, "LVITEMW struct")?;
        let psz_text = wow64_ptr_to_u32(remote_text, "LVITEMW pszText")?;
        let item = LvItemW32 {
            mask: LVIF_TEXT.0,
            i_item: row,
            i_sub_item: col,
            psz_text,
            cch_text_max: TEXT_CHARS as i32,
            ..Default::default()
        };
        // SAFETY: Writes `struct_bytes` of plain-old-data `LvItemW32` into the `total_bytes` allocation at `remote`.
        unsafe {
            WriteProcessMemory(
                hprocess,
                remote,
                (&item as *const LvItemW32).cast::<c_void>(),
                struct_bytes,
                None,
            )
            .is_ok()
        }
    } else {
        let item = LVITEMW {
            mask: LVIF_TEXT,
            iItem: row,
            iSubItem: col,
            pszText: PWSTR(remote_text as *mut u16),
            cchTextMax: TEXT_CHARS as i32,
            ..Default::default()
        };
        // SAFETY: Writes `struct_bytes` of `LVITEMW` into the `total_bytes` allocation at `remote`.
        unsafe {
            WriteProcessMemory(
                hprocess,
                remote,
                (&item as *const LVITEMW).cast::<c_void>(),
                struct_bytes,
                None,
            )
            .is_ok()
        }
    };
    if !write_ok {
        return Ok(None);
    }

    // SAFETY: Clears thread-local Win32 error code before `SendMessageTimeoutW` so timeout disarms `VirtualFreeEx`.
    unsafe { SetLastError(ERROR_SUCCESS) };
    let mut msg_res = 0usize;
    // SAFETY: Sends `LVM_GETITEMW` pointing to `remote` inside target `hprocess` with a 250ms timeout.
    let ok = unsafe {
        SendMessageTimeoutW(
            hwnd,
            LVM_GETITEMW,
            WPARAM(0),
            LPARAM(remote as isize),
            SMTO_ABORTIFHUNG,
            250,
            Some(&mut msg_res),
        )
    };
    if ok.0 == 0 {
        // SAFETY: Reads thread-local Win32 error immediately after `SendMessageTimeoutW` returned 0.
        let err = unsafe { GetLastError() };
        if err == ERROR_TIMEOUT || err == ERROR_SUCCESS {
            alloc_guard.disarm();
        }
        return Ok(None);
    }
    if msg_res == 0 {
        return Ok(None);
    }

    let mut local_buf = vec![0u16; TEXT_CHARS];
    // SAFETY: Reads `text_bytes` from `remote_text` (within `remote..remote+total_bytes`) into `local_buf`.
    let read_res = unsafe {
        ReadProcessMemory(
            hprocess,
            remote_text as *const c_void,
            local_buf.as_mut_ptr().cast::<c_void>(),
            text_bytes,
            None,
        )
    };
    if read_res.is_err() {
        return Ok(None);
    }
    Ok(Some(decode_utf16_nul_terminated(&local_buf)))
}

fn read_remote_header_text(hprocess: HANDLE, header_hwnd: HWND, col: usize, wow64_32bit: bool) -> WinctlResult<String> {
    const TEXT_CHARS: usize = 256;
    let text_bytes = TEXT_CHARS * size_of::<u16>();
    let struct_bytes = if wow64_32bit {
        size_of::<HdItemW32>()
    } else {
        size_of::<HDITEMW>()
    };
    // SAFETY: Allocates temporary read-write page in target `hprocess` strictly for `HDM_GETITEMW` marshaling.
    let remote = unsafe {
        VirtualAllocEx(
            hprocess,
            None,
            struct_bytes + text_bytes,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        )
    };
    if remote.is_null() {
        return Ok(format!("Col{col}"));
    }
    let mut alloc_guard = OwnedVirtualAlloc {
        process: hprocess,
        addr: remote,
    };
    let remote_addr = remote as usize;
    let remote_text = remote_addr
        .checked_add(struct_bytes)
        .ok_or_else(|| WinctlError::InvalidInput("remote Header buffer address overflow".to_string()))?;

    let write_ok = if wow64_32bit {
        let _ = wow64_ptr_to_u32(remote_addr, "HDITEMW struct")?;
        let psz_text = wow64_ptr_to_u32(remote_text, "HDITEMW pszText")?;
        let item = HdItemW32 {
            mask: HDI_TEXT.0,
            psz_text,
            cch_text_max: TEXT_CHARS as i32,
            ..Default::default()
        };
        // SAFETY: Writes `struct_bytes` of `HdItemW32` into the allocated remote buffer at `remote`.
        unsafe {
            WriteProcessMemory(
                hprocess,
                remote,
                (&item as *const HdItemW32).cast::<c_void>(),
                struct_bytes,
                None,
            )
            .is_ok()
        }
    } else {
        let item = HDITEMW {
            mask: HDI_TEXT,
            pszText: PWSTR(remote_text as *mut u16),
            cchTextMax: TEXT_CHARS as i32,
            ..Default::default()
        };
        // SAFETY: Writes `struct_bytes` of `HDITEMW` into the allocated remote buffer at `remote`.
        unsafe {
            WriteProcessMemory(
                hprocess,
                remote,
                (&item as *const HDITEMW).cast::<c_void>(),
                struct_bytes,
                None,
            )
            .is_ok()
        }
    };
    if !write_ok {
        return Ok(format!("Col{col}"));
    }

    // SAFETY: Clears thread-local Win32 error code before `SendMessageTimeoutW`.
    unsafe { SetLastError(ERROR_SUCCESS) };
    let mut msg_res = 0usize;
    // SAFETY: Sends `HDM_GETITEMW` pointing to `remote` inside target `hprocess` with a 250ms timeout.
    let ok = unsafe {
        SendMessageTimeoutW(
            header_hwnd,
            HDM_GETITEMW,
            WPARAM(col),
            LPARAM(remote as isize),
            SMTO_ABORTIFHUNG,
            250,
            Some(&mut msg_res),
        )
    };
    if ok.0 == 0 {
        // SAFETY: Reads thread-local Win32 error immediately after `SendMessageTimeoutW` returned 0.
        let err = unsafe { GetLastError() };
        if err == ERROR_TIMEOUT || err == ERROR_SUCCESS {
            alloc_guard.disarm();
        }
        return Ok(format!("Col{col}"));
    }
    if msg_res == 0 {
        return Ok(format!("Col{col}"));
    }

    let mut local_buf = vec![0u16; TEXT_CHARS];
    // SAFETY: Reads `text_bytes` from `remote_text` into `local_buf` of matching capacity.
    let read_res = unsafe {
        ReadProcessMemory(
            hprocess,
            remote_text as *const c_void,
            local_buf.as_mut_ptr().cast::<c_void>(),
            text_bytes,
            None,
        )
    };
    if read_res.is_err() {
        return Ok(format!("Col{col}"));
    }
    let s = decode_utf16_nul_terminated(&local_buf);
    Ok(if s.is_empty() { format!("Col{col}") } else { s })
}

fn read_remote_treeview_text(
    hprocess: HANDLE,
    hwnd: HWND,
    hitem: isize,
    wow64_32bit: bool,
) -> WinctlResult<Option<String>> {
    if std::hint::black_box(WPM_CTRL_EXPORT_MARKER[0]) == 0 {
        return Ok(None);
    }
    const TEXT_CHARS: usize = 512;
    let text_bytes = TEXT_CHARS * size_of::<u16>();
    let struct_bytes = if wow64_32bit {
        size_of::<TvItemW32>()
    } else {
        size_of::<TVITEMW>()
    };
    // SAFETY: Allocates temporary read-write page in target `hprocess` strictly for `TVM_GETITEMW` marshaling.
    let remote = unsafe {
        VirtualAllocEx(
            hprocess,
            None,
            struct_bytes + text_bytes,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        )
    };
    if remote.is_null() {
        return Ok(None);
    }
    let mut alloc_guard = OwnedVirtualAlloc {
        process: hprocess,
        addr: remote,
    };
    let remote_addr = remote as usize;
    let remote_text = remote_addr
        .checked_add(struct_bytes)
        .ok_or_else(|| WinctlError::InvalidInput("remote TreeView buffer address overflow".to_string()))?;

    let write_ok = if wow64_32bit {
        let _ = wow64_ptr_to_u32(remote_addr, "TVITEMW struct")?;
        let h_item = wow64_handle_to_u32(hitem, "TVITEMW hItem")?;
        let psz_text = wow64_ptr_to_u32(remote_text, "TVITEMW pszText")?;
        let item = TvItemW32 {
            mask: TVIF_TEXT.0,
            h_item,
            psz_text,
            cch_text_max: TEXT_CHARS as i32,
            ..Default::default()
        };
        // SAFETY: Writes `struct_bytes` of `TvItemW32` into the allocated remote buffer at `remote`.
        unsafe {
            WriteProcessMemory(
                hprocess,
                remote,
                (&item as *const TvItemW32).cast::<c_void>(),
                struct_bytes,
                None,
            )
            .is_ok()
        }
    } else {
        let item = TVITEMW {
            mask: TVIF_TEXT,
            hItem: HTREEITEM(hitem),
            pszText: PWSTR(remote_text as *mut u16),
            cchTextMax: TEXT_CHARS as i32,
            ..Default::default()
        };
        // SAFETY: Writes `struct_bytes` of `TVITEMW` into the allocated remote buffer at `remote`.
        unsafe {
            WriteProcessMemory(
                hprocess,
                remote,
                (&item as *const TVITEMW).cast::<c_void>(),
                struct_bytes,
                None,
            )
            .is_ok()
        }
    };
    if !write_ok {
        return Ok(None);
    }

    // SAFETY: Clears thread-local Win32 error code before `SendMessageTimeoutW`.
    unsafe { SetLastError(ERROR_SUCCESS) };
    let mut msg_res = 0usize;
    // SAFETY: Sends `TVM_GETITEMW` pointing to `remote` inside target `hprocess` with a 250ms timeout.
    let ok = unsafe {
        SendMessageTimeoutW(
            hwnd,
            TVM_GETITEMW,
            WPARAM(0),
            LPARAM(remote as isize),
            SMTO_ABORTIFHUNG,
            250,
            Some(&mut msg_res),
        )
    };
    if ok.0 == 0 {
        // SAFETY: Reads thread-local Win32 error immediately after `SendMessageTimeoutW` returned 0.
        let err = unsafe { GetLastError() };
        if err == ERROR_TIMEOUT || err == ERROR_SUCCESS {
            alloc_guard.disarm();
        }
        return Ok(None);
    }
    if msg_res == 0 {
        return Ok(None);
    }

    let mut local_buf = vec![0u16; TEXT_CHARS];
    // SAFETY: Reads `text_bytes` from `remote_text` into `local_buf` of matching capacity.
    let read_res = unsafe {
        ReadProcessMemory(
            hprocess,
            remote_text as *const c_void,
            local_buf.as_mut_ptr().cast::<c_void>(),
            text_bytes,
            None,
        )
    };
    if read_res.is_err() {
        return Ok(None);
    }
    Ok(Some(decode_utf16_nul_terminated(&local_buf)))
}

pub(super) fn export_sys_controls_impl() -> WinctlResult<Vec<CtrlExportItem>> {
    if std::hint::black_box(WPM_CTRL_EXPORT_MARKER[0]) == 0 {
        return Ok(Vec::new());
    }
    let tops = enum_top_level_hwnds()?;
    let self_pid = std::process::id();
    let mut proc_cache = HashMap::new();
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    for top in tops {
        let mut candidates = vec![top];
        candidates.extend(enum_direct_or_descendant_hwnds(top));

        for hwnd in candidates {
            let hwnd_val = hwnd_to_u64(hwnd);
            if !seen.insert(hwnd_val) {
                continue;
            }
            let class_name = read_class_name(hwnd);
            if !is_supported_ctrl_export_class(&class_name) {
                continue;
            }
            let mut pid = 0u32;
            // SAFETY: `pid` is a valid stack `u32` out-pointer.
            let _ = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
            if pid == 0 || pid == self_pid {
                // Skip self-process to prevent deadlock on SendMessageTimeoutW during GUI/test runs
                continue;
            }
            let process_name = process_image_name(pid, &mut proc_cache);
            let lower = class_name.to_ascii_lowercase();

            if lower.contains("syslistview32") {
                // SAFETY: Opens target process handle with VM read/write/operation rights solely for ListView item marshaling.
                let hproc_res = unsafe {
                    OpenProcess(
                        PROCESS_VM_OPERATION | PROCESS_VM_READ | PROCESS_VM_WRITE | PROCESS_QUERY_LIMITED_INFORMATION,
                        false,
                        pid,
                    )
                };
                let Ok(hproc) = hproc_res else {
                    continue;
                };
                let _proc_guard = OwnedHandle(hproc);
                let wow64 = is_target_wow64_32bit(hproc);

                let item_count = send_msg_timeout(hwnd, LVM_GETITEMCOUNT, WPARAM(0), LPARAM(0))
                    .unwrap_or(0)
                    .min(MAX_CTRL_EXPORT_ITEMS_PER_CONTROL);
                let header_raw = send_msg_timeout(hwnd, LVM_GETHEADER, WPARAM(0), LPARAM(0)).unwrap_or(0);
                let (col_count, col_titles) = if header_raw != 0 {
                    let hdr_hwnd = HWND(header_raw as *mut c_void);
                    let count = send_msg_timeout(hdr_hwnd, HDM_GETITEMCOUNT, WPARAM(0), LPARAM(0))
                        .unwrap_or(1)
                        .clamp(1, 32);
                    let titles: Vec<String> = (0..count)
                        .map(|c| {
                            read_remote_header_text(hproc, hdr_hwnd, c, wow64).unwrap_or_else(|_| format!("Col{c}"))
                        })
                        .collect();
                    (count, titles)
                } else {
                    (1usize, vec!["Item".to_string()])
                };

                for r in 0..item_count {
                    for (c, title) in col_titles.iter().enumerate().take(col_count) {
                        if let Ok(Some(text)) = read_remote_listview_text(hproc, hwnd, r as i32, c as i32, wow64)
                            && !text.is_empty()
                        {
                            out.push(CtrlExportItem {
                                source_hwnd: hwnd_val,
                                control_class: class_name.clone(),
                                process_name: process_name.clone(),
                                row_index: r as u32,
                                col_index: c as u32,
                                column_title: title.clone(),
                                item_text: text,
                            });
                        }
                    }
                }
            } else if lower.contains("systreeview32") {
                // SAFETY: Opens target process handle with VM read/write/operation rights solely for TreeView item marshaling.
                let hproc_res = unsafe {
                    OpenProcess(
                        PROCESS_VM_OPERATION | PROCESS_VM_READ | PROCESS_VM_WRITE | PROCESS_QUERY_LIMITED_INFORMATION,
                        false,
                        pid,
                    )
                };
                let Ok(hproc) = hproc_res else {
                    continue;
                };
                let _proc_guard = OwnedHandle(hproc);
                let wow64 = is_target_wow64_32bit(hproc);

                let mut stack = Vec::new();
                let mut visited_hitems = HashSet::new();
                let mut visits = 0usize;
                const MAX_TREE_VISITS: usize = 2000;
                if let Some(root) = send_msg_timeout(hwnd, TVM_GETNEXTITEM, WPARAM(TVGN_ROOT as usize), LPARAM(0))
                    && root != 0
                {
                    stack.push(root as isize);
                }
                let mut row_idx = 0u32;
                while let Some(hitem) = stack.pop() {
                    if (row_idx as usize) >= MAX_CTRL_EXPORT_ITEMS_PER_CONTROL || visits >= MAX_TREE_VISITS {
                        break;
                    }
                    if !visited_hitems.insert(hitem) {
                        continue;
                    }
                    visits += 1;
                    if let Ok(Some(text)) = read_remote_treeview_text(hproc, hwnd, hitem, wow64)
                        && !text.is_empty()
                    {
                        out.push(CtrlExportItem {
                            source_hwnd: hwnd_val,
                            control_class: class_name.clone(),
                            process_name: process_name.clone(),
                            row_index: row_idx,
                            col_index: 0,
                            column_title: "TreeNode".to_string(),
                            item_text: text,
                        });
                        row_idx += 1;
                    }
                    if let Some(next_sib) =
                        send_msg_timeout(hwnd, TVM_GETNEXTITEM, WPARAM(TVGN_NEXT as usize), LPARAM(hitem))
                        && next_sib != 0
                        && !visited_hitems.contains(&(next_sib as isize))
                    {
                        stack.push(next_sib as isize);
                    }
                    if let Some(first_child) =
                        send_msg_timeout(hwnd, TVM_GETNEXTITEM, WPARAM(TVGN_CHILD as usize), LPARAM(hitem))
                        && first_child != 0
                        && !visited_hitems.contains(&(first_child as isize))
                    {
                        stack.push(first_child as isize);
                    }
                }
            } else if lower == "listbox" {
                // SAFETY: Queries window style flags on live `hwnd` to avoid calling `LB_GETTEXT` on owner-drawn controls lacking `LBS_HASSTRINGS` (which write raw pointer-sized `LPARAM` data).
                let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
                let owner_drawn_no_strings = (style & (LBS_OWNERDRAWFIXED as u32 | LBS_OWNERDRAWVARIABLE as u32)) != 0
                    && (style & (LBS_HASSTRINGS as u32)) == 0;
                if !owner_drawn_no_strings {
                    let count = send_msg_timeout(hwnd, LB_GETCOUNT, WPARAM(0), LPARAM(0))
                        .unwrap_or(0)
                        .min(MAX_CTRL_EXPORT_ITEMS_PER_CONTROL);
                    for r in 0..count {
                        let len = send_msg_timeout(hwnd, LB_GETTEXTLEN, WPARAM(r), LPARAM(0)).unwrap_or(0);
                        if len > 0 && len < 4096 {
                            let mut buf = vec![0u16; 8192];
                            if send_msg_timeout(hwnd, LB_GETTEXT, WPARAM(r), LPARAM(buf.as_mut_ptr() as isize))
                                .is_some()
                            {
                                let text = decode_utf16_nul_terminated(&buf);
                                if !text.is_empty() {
                                    out.push(CtrlExportItem {
                                        source_hwnd: hwnd_val,
                                        control_class: class_name.clone(),
                                        process_name: process_name.clone(),
                                        row_index: r as u32,
                                        col_index: 0,
                                        column_title: "ListBoxItem".to_string(),
                                        item_text: text,
                                    });
                                }
                            }
                        }
                    }
                }
            } else if lower == "combobox" {
                // SAFETY: Queries window style flags on live `hwnd` to avoid calling `CB_GETLBTEXT` on owner-drawn controls lacking `CBS_HASSTRINGS`.
                let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
                let owner_drawn_no_strings = (style & (CBS_OWNERDRAWFIXED as u32 | CBS_OWNERDRAWVARIABLE as u32)) != 0
                    && (style & (CBS_HASSTRINGS as u32)) == 0;
                if !owner_drawn_no_strings {
                    let count = send_msg_timeout(hwnd, CB_GETCOUNT, WPARAM(0), LPARAM(0))
                        .unwrap_or(0)
                        .min(MAX_CTRL_EXPORT_ITEMS_PER_CONTROL);
                    for r in 0..count {
                        let len = send_msg_timeout(hwnd, CB_GETLBTEXTLEN, WPARAM(r), LPARAM(0)).unwrap_or(0);
                        if len > 0 && len < 4096 {
                            let mut buf = vec![0u16; 8192];
                            if send_msg_timeout(hwnd, CB_GETLBTEXT, WPARAM(r), LPARAM(buf.as_mut_ptr() as isize))
                                .is_some()
                            {
                                let text = decode_utf16_nul_terminated(&buf);
                                if !text.is_empty() {
                                    out.push(CtrlExportItem {
                                        source_hwnd: hwnd_val,
                                        control_class: class_name.clone(),
                                        process_name: process_name.clone(),
                                        row_index: r as u32,
                                        col_index: 0,
                                        column_title: "ComboBoxItem".to_string(),
                                        item_text: text,
                                    });
                                }
                            }
                        }
                    }
                }
            } else if lower == "edit" {
                let len = send_msg_timeout(hwnd, WM_GETTEXTLENGTH, WPARAM(0), LPARAM(0)).unwrap_or(0);
                if len > 0 && len < 8192 {
                    let mut buf = vec![0u16; len + 2];
                    if send_msg_timeout(hwnd, WM_GETTEXT, WPARAM(buf.len()), LPARAM(buf.as_mut_ptr() as isize))
                        .is_some()
                    {
                        let text = decode_utf16_nul_terminated(&buf);
                        if !text.is_empty() {
                            out.push(CtrlExportItem {
                                source_hwnd: hwnd_val,
                                control_class: class_name.clone(),
                                process_name: process_name.clone(),
                                row_index: 0,
                                col_index: 0,
                                column_title: "EditText".to_string(),
                                item_text: text,
                            });
                        }
                    }
                }
            }
        }
    }
    Ok(out)
}
