mod clipboard_input;
mod ctrl_remote;
mod fonts_media;
mod guards;
mod window_ops;

use winctl2rust_core::WinctlResult;
use windows::Win32::System::Ole::CF_UNICODETEXT;

use crate::backend::{
    ClipboardControlResult, ClipboardFormatEntry, CtrlExportItem, DesktopBackend, HotkeyEntry, HotkeyProbeResult,
    InstalledFontEntry, KeyStateEntry, RawVideoFrame, TopWindowInfo, TreeControlOp, TreeWindowNode, WebcamDeviceInfo,
    WindowControlResult, WindowListerOp, WindowPropInfo, WindowPropOp,
};

#[derive(Debug, Default, Clone, Copy)]
pub struct Win32DesktopBackend;

impl Win32DesktopBackend {
    pub fn new() -> Self {
        Self
    }
}

impl DesktopBackend for Win32DesktopBackend {
    fn list_window_props(&self) -> WinctlResult<Vec<WindowPropInfo>> {
        window_ops::list_window_props_impl()
    }

    fn control_window_prop(&self, hwnd_val: u64, op: &WindowPropOp) -> WinctlResult<WindowControlResult> {
        window_ops::control_window_prop_impl(hwnd_val, op)
    }

    fn list_top_windows(&self) -> WinctlResult<Vec<TopWindowInfo>> {
        window_ops::list_top_windows_impl()
    }

    fn control_top_window(&self, hwnd_val: u64, op: &WindowListerOp) -> WinctlResult<WindowControlResult> {
        window_ops::control_top_window_impl(hwnd_val, op)
    }

    fn list_window_tree(&self) -> WinctlResult<Vec<TreeWindowNode>> {
        window_ops::list_window_tree_impl()
    }

    fn control_tree_window(&self, hwnd_val: u64, op: &TreeControlOp) -> WinctlResult<WindowControlResult> {
        window_ops::control_tree_window_impl(hwnd_val, op)
    }

    fn export_sys_controls(&self) -> WinctlResult<Vec<CtrlExportItem>> {
        ctrl_remote::export_sys_controls_impl()
    }

    fn inspect_clipboard(&self) -> WinctlResult<Vec<ClipboardFormatEntry>> {
        clipboard_input::inspect_clipboard_impl()
    }

    fn clear_clipboard(&self) -> WinctlResult<ClipboardControlResult> {
        clipboard_input::clear_clipboard_impl()
    }

    fn set_clipboard_text(&self, text: &str) -> WinctlResult<ClipboardControlResult> {
        let utf16_bytes: Vec<u8> = text
            .encode_utf16()
            .chain(std::iter::once(0u16))
            .flat_map(u16::to_le_bytes)
            .collect();
        self.set_clipboard_payload(u32::from(CF_UNICODETEXT.0), &utf16_bytes)
    }

    fn set_clipboard_payload(&self, format_id: u32, payload: &[u8]) -> WinctlResult<ClipboardControlResult> {
        self.set_clipboard_formats(&[(format_id, payload.to_vec())])
    }

    fn set_clipboard_formats(&self, formats: &[(u32, Vec<u8>)]) -> WinctlResult<ClipboardControlResult> {
        clipboard_input::set_clipboard_formats_impl(formats)
    }

    fn monitor_clipboard_update(&self, timeout_ms: u32) -> WinctlResult<Option<ClipboardFormatEntry>> {
        clipboard_input::monitor_clipboard_update_impl(timeout_ms)
    }

    fn probe_hotkeys(&self) -> WinctlResult<Vec<HotkeyEntry>> {
        clipboard_input::probe_hotkeys_impl()
    }

    fn probe_single_hotkey(&self, modifiers: u32, vk_code: u32) -> WinctlResult<HotkeyProbeResult> {
        clipboard_input::probe_single_hotkey_impl(modifiers, vk_code)
    }

    fn query_keyboard_state(&self) -> WinctlResult<Vec<KeyStateEntry>> {
        clipboard_input::query_keyboard_state_impl()
    }

    fn list_installed_fonts(&self) -> WinctlResult<Vec<InstalledFontEntry>> {
        fonts_media::list_installed_fonts_impl()
    }

    fn list_webcam_devices(&self) -> WinctlResult<Vec<WebcamDeviceInfo>> {
        fonts_media::list_webcam_devices_impl()
    }

    fn capture_webcam_frame(&self, device_index: u32) -> WinctlResult<RawVideoFrame> {
        fonts_media::capture_webcam_frame_impl(device_index)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::{BTreeSet, HashMap};
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::rc::Rc;

    use winctl2rust_core::WinctlError;
    use windows::Win32::Foundation::{COLORREF, HWND};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, GA_PARENT, GetAncestor, LWA_ALPHA, RegisterClassExW, SetLayeredWindowAttributes, WNDCLASSEXW,
        WS_CHILD, WS_EX_LAYERED, WS_OVERLAPPEDWINDOW,
    };
    use windows::core::w;

    use super::fonts_media::{enumerate_gdi_font_families, expand_percent_env_vars_with, merge_gdi_font_families};
    use super::guards::{ActivateShutdown, ActivateShutdownGuard, OwnedHwnd, clipboard_listener_wndproc};
    use super::window_ops::{hwnd_to_u64, query_window_opacity, resolve_window_depth_with};
    use super::*;

    struct MockMfSessionGuard(Rc<RefCell<Vec<&'static str>>>);

    impl Drop for MockMfSessionGuard {
        fn drop(&mut self) {
            self.0.borrow_mut().push("MFShutdown");
        }
    }

    struct MockActivate(Rc<RefCell<Vec<&'static str>>>);

    impl ActivateShutdown for MockActivate {
        fn shutdown_object(&self) {
            self.0.borrow_mut().push("ShutdownObject");
        }
    }

    struct MockSourceDrop(Rc<RefCell<Vec<&'static str>>>);

    impl Drop for MockSourceDrop {
        fn drop(&mut self) {
            self.0.borrow_mut().push("ReleaseSource");
        }
    }

    #[test]
    fn activate_shutdown_guard_runs_before_mf_teardown_on_early_error() {
        let events = Rc::new(RefCell::new(Vec::new()));
        let simulate_early_failure = || -> WinctlResult<()> {
            let _mf = MockMfSessionGuard(Rc::clone(&events));
            let act = MockActivate(Rc::clone(&events));
            let mut shutdown_guard = ActivateShutdownGuard::unarmed(&act);
            let _source = MockSourceDrop(Rc::clone(&events));
            shutdown_guard.arm();

            // Simulate early `?` failure after `ActivateObject()` (e.g. unsupported subtype or `ReadSample` error)
            Err::<(), WinctlError>(WinctlError::HardwareUnavailable(
                "simulated ReadSample failure".to_string(),
            ))?;
            Ok(())
        };

        assert!(simulate_early_failure().is_err());
        assert_eq!(
            *events.borrow(),
            vec!["ReleaseSource", "ShutdownObject", "MFShutdown"],
            "COM source must drop first, followed by ShutdownObject(), followed by MFShutdown()"
        );
    }

    #[test]
    fn activate_shutdown_guard_skips_shutdown_when_activate_fails() {
        let events = Rc::new(RefCell::new(Vec::new()));
        let simulate_pre_activate_failure = || -> WinctlResult<()> {
            let _mf = MockMfSessionGuard(Rc::clone(&events));
            let act = MockActivate(Rc::clone(&events));
            let _shutdown_guard = ActivateShutdownGuard::unarmed(&act);
            Err::<(), WinctlError>(WinctlError::HardwareUnavailable("ActivateObject failed".to_string()))?;
            Ok(())
        };

        assert!(simulate_pre_activate_failure().is_err());
        assert_eq!(*events.borrow(), vec!["MFShutdown"]);
    }

    #[test]
    fn resolve_window_depth_handles_multi_level_out_of_order_and_cycles() {
        let mut cache = HashMap::from([(100u64, 0u32)]);
        let parents = HashMap::from([
            (200u64, 100u64),
            (300u64, 200u64),
            (400u64, 300u64),
            (500u64, 600u64),
            (600u64, 500u64), // cycle
        ]);
        let lookup = |id: u64| parents.get(&id).copied().unwrap_or(0);

        // Out-of-order: resolve great-grandchild before child/grandchild
        assert_eq!(resolve_window_depth_with(400, &mut cache, lookup), 3);
        assert_eq!(cache.get(&300), Some(&2));
        assert_eq!(cache.get(&200), Some(&1));
        assert_eq!(resolve_window_depth_with(200, &mut cache, lookup), 1);

        // Cycle terminates cleanly with bounded non-zero depth
        assert_eq!(resolve_window_depth_with(500, &mut cache, lookup), 2);
        // Unknown parent falls back to depth 1
        assert_eq!(resolve_window_depth_with(999, &mut cache, lookup), 1);
    }

    #[test]
    fn merge_gdi_font_families_is_deterministic_and_deduplicates() {
        let mut entries = vec![InstalledFontEntry {
            family: "Segoe UI".to_string(),
            subfamily: "Regular".to_string(),
            full_name: "Segoe UI".to_string(),
            postscript_name: "SegoeUI".to_string(),
            font_format: "TrueType".to_string(),
            weight_class: 400,
            width_class: 5,
            fs_type: 0,
            panose: String::new(),
            version: String::new(),
            source_path: "C:\\Windows\\Fonts\\segoeui.ttf".to_string(),
            face_index: 0,
        }];
        let gdi = BTreeSet::from([
            "segoe ui".to_string(),
            "Fixedsys".to_string(),
            "Terminal".to_string(),
            "".to_string(),
        ]);

        merge_gdi_font_families(&mut entries, &gdi);
        let families: Vec<&str> = entries.iter().map(|e| e.family.as_str()).collect();
        assert_eq!(families, vec!["Segoe UI", "Fixedsys", "Terminal"]);
        assert_eq!(entries[1].font_format, "GdiFamily");
        assert_eq!(entries[2].font_format, "GdiFamily");
    }

    #[test]
    fn win32_live_gdi_fonts_layered_opacity_and_multi_level_tree() {
        // 1. GDI EnumFontFamiliesExW returns non-empty families
        let gdi_families = enumerate_gdi_font_families();
        assert!(
            !gdi_families.is_empty(),
            "EnumFontFamiliesExW should return at least one GDI font family"
        );

        // 2. Hidden layered top-level -> child -> grandchild hierarchy
        // SAFETY: Queries current executable module handle.
        let hinst = unsafe { GetModuleHandleW(None) }.unwrap();
        let class_name = w!("WinctlTestTreePropsClass");
        let wc = WNDCLASSEXW {
            cbSize: u32::try_from(size_of::<WNDCLASSEXW>()).unwrap_or(u32::MAX),
            lpfnWndProc: Some(clipboard_listener_wndproc),
            hInstance: hinst.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        // SAFETY: Registers test window class with valid `WNDCLASSEXW`.
        let _ = unsafe { RegisterClassExW(&raw const wc) };

        // SAFETY: Creates hidden layered top-level window destroyed by `_top_guard` on scope exit.
        let top = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED,
                class_name,
                w!("WinctlTestTop"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                120,
                80,
                None,
                None,
                Some(hinst.into()),
                None,
            )
        }
        .unwrap();
        let _top_guard = OwnedHwnd(top);
        // SAFETY: `top` was created with `WS_EX_LAYERED`.
        unsafe { SetLayeredWindowAttributes(top, COLORREF(0), 137, LWA_ALPHA) }.unwrap();

        // SAFETY: Creates child `STATIC` control under `top`, destroyed by `_child_guard` before `_top_guard`.
        let child = unsafe {
            CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!("WinctlTestChild"),
                WS_CHILD,
                4,
                4,
                80,
                40,
                Some(top),
                None,
                Some(hinst.into()),
                None,
            )
        }
        .unwrap();
        let _child_guard = OwnedHwnd(child);

        // SAFETY: Creates grandchild `EDIT` control under `child`, destroyed by `_grandchild_guard` before `_child_guard`.
        let grandchild = unsafe {
            CreateWindowExW(
                Default::default(),
                w!("EDIT"),
                w!("WinctlTestGrandchild"),
                WS_CHILD,
                2,
                2,
                40,
                20,
                Some(child),
                None,
                Some(hinst.into()),
                None,
            )
        }
        .unwrap();
        let _grandchild_guard = OwnedHwnd(grandchild);

        let top_id = hwnd_to_u64(top);
        let child_id = hwnd_to_u64(child);
        let grandchild_id = hwnd_to_u64(grandchild);

        // Direct opacity query matches LWA_ALPHA = 137
        assert_eq!(query_window_opacity(top, WS_EX_LAYERED.0 as u64), 137);

        let backend = Win32DesktopBackend::new();
        let props = backend.list_window_props().unwrap();
        let top_prop = props
            .iter()
            .find(|p| p.hwnd == top_id)
            .expect("top layered window should be in list_window_props");
        assert_eq!(top_prop.opacity, 137);
        let child_prop = props
            .iter()
            .find(|p| p.hwnd == child_id)
            .expect("child window should be in list_window_props");
        assert_eq!(child_prop.parent_hwnd, top_id);

        // Direct GA_PARENT chain depth computation yields 0, 1, 2
        let mut depth_cache = HashMap::from([(top_id, 0u32)]);
        let get_parent = |id: u64| {
            // SAFETY: `GetAncestor` safely resolves parent `HWND` for live test windows.
            hwnd_to_u64(unsafe { GetAncestor(HWND(usize::try_from(id).unwrap_or(0) as *mut c_void), GA_PARENT) })
        };
        assert_eq!(resolve_window_depth_with(child_id, &mut depth_cache, get_parent), 1);
        assert_eq!(
            resolve_window_depth_with(grandchild_id, &mut depth_cache, get_parent),
            2
        );

        let tree = backend.list_window_tree().unwrap();
        if let Some(t) = tree.iter().find(|n| n.hwnd == top_id) {
            assert_eq!(t.depth, 0);
            if let Some(c) = tree.iter().find(|n| n.hwnd == child_id) {
                assert_eq!(c.depth, 1);
                assert_eq!(c.parent_hwnd, top_id);
            }
            if let Some(gc) = tree.iter().find(|n| n.hwnd == grandchild_id) {
                assert_eq!(gc.depth, 2);
                assert_eq!(gc.parent_hwnd, child_id);
            }
        }
    }

    #[test]
    fn expand_percent_env_vars_handles_reg_expand_sz_patterns() {
        let lookup = |name: &str| -> Option<String> {
            match name.to_ascii_lowercase().as_str() {
                "systemroot" => Some("C:\\Windows".to_string()),
                "localappdata" => Some("C:\\Users\\Alice\\AppData\\Local".to_string()),
                _ => None,
            }
        };
        assert_eq!(
            expand_percent_env_vars_with("%SystemRoot%\\Fonts\\arial.ttf", lookup),
            "C:\\Windows\\Fonts\\arial.ttf"
        );
        assert_eq!(
            expand_percent_env_vars_with("%LOCALAPPDATA%\\Microsoft\\Windows\\Fonts\\Custom.otf", lookup),
            "C:\\Users\\Alice\\AppData\\Local\\Microsoft\\Windows\\Fonts\\Custom.otf"
        );
        assert_eq!(
            expand_percent_env_vars_with("%UNKNOWN%\\Fonts\\%SystemRoot%", lookup),
            "%UNKNOWN%\\Fonts\\C:\\Windows"
        );
        assert_eq!(
            expand_percent_env_vars_with("%%\\unclosed%SystemRoot", lookup),
            "%%\\unclosed%SystemRoot"
        );
    }
}
